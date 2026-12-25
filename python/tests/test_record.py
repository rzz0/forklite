"""The record of an episode says what the episode and its branches did.

Generated histories are held to a model that knows each version by a number of
its own, and is told by `same_as`, on snapshots it holds for that one question,
whether a statement made a new one. The rest is by hand: each way a statement
ends, what is not kept, what a record holds alive, threads, and an interrupt
at every step.

A drawing is read back by a parser that knows the few lines a drawing is made
of and the few characters a label may have, and is held to the dictionary.
"""

import dis
import gc
import json
import queue
import re
import sqlite3
import sys
import threading
import unittest.mock

import pytest
from hypothesis import given, settings
from hypothesis import strategies as st

import forklite
import forklite.env
from forklite import _record
from forklite.env import Environment, Episode, Record
from test_map import without_the_collector

ROWS = 30
COUNT = "SELECT count(*) FROM t"
WAIT = 30


def image():
    conn = sqlite3.connect(":memory:", isolation_level=None)
    conn.execute("CREATE TABLE t(id INTEGER PRIMARY KEY, u UNIQUE, v, pad)")
    conn.executemany("INSERT INTO t VALUES (?, ?, 0, '')", [(n, n) for n in range(1, ROWS + 1)])
    data = conn.serialize()
    conn.close()
    return data


IMAGE = image()


def fields(entry):
    names = [name for name in vars(type(entry)) if not name.startswith("_")]
    return {name: getattr(entry, name) for name in names}


def everything(record):
    """All a record says, as JSON would have it."""
    return {
        "episodes": [fields(one) for one in record.episodes],
        "states": [fields(one) for one in record.states],
        "events": [fields(one) for one in record.events],
        "left_out": record.left_out,
    }


def moves(record):
    return [(one.kind, one.episode, one.left, one.reached) for one in record.events]


def states(record):
    return [(one.number, one.parent, one.origin) for one in record.states]


def assert_whole(record):
    """What is true of every record, whatever was done and left out."""
    episodes, found, events = record.episodes, record.states, record.events
    assert [one.number for one in episodes] == list(range(1, len(episodes) + 1))
    assert [one.number for one in found] == list(range(1, len(found) + 1))
    numbers = {one.number for one in found}
    assert all(one.parent is None or one.parent < one.number for one in found)
    assert all((one.parent is None) == (one.origin != "statement") for one in found)
    assert [one.origin for one in found].count("start") == 1 and found[0].origin == "start"
    made = {event.branch: event for event in events if event.branch is not None}
    assert sorted(made) == [one.number for one in episodes[1:]]
    for one in episodes:
        assert one.state in numbers
        if one.number > 1:
            event = made[one.number]
            assert (event.episode, event.reached) == (one.parent, one.state)
    at = {one.number: one.state for one in episodes}
    for event in events:
        assert event.episode in at and {event.left, event.reached} <= numbers
        assert event.kind in ("sql", "rewind", "reset", "branch")
        assert (event.kind == "branch") == (event.branch is not None)
        assert (event.kind == "sql") == (event.ended is not None)
    data = record.to_dict()
    assert_same(data, {"format": 1, **everything(record)})
    assert_same(json.loads(json.dumps(data, allow_nan=False)), data)


def assert_same(found, wanted):
    """That two values are equal. Where they are not pytest compares them
    character by character, which is too slow for a drawing or a long text."""
    if found == wanted:
        return
    while type(found) is type(wanted) and isinstance(found, (dict, list, tuple)):
        keys = [set(one) if isinstance(one, dict) else len(one) for one in (found, wanted)]
        if keys[0] != keys[1]:
            break
        each = found if isinstance(found, dict) else range(len(found))
        found, wanted = next((found[k], wanted[k]) for k in each if found[k] != wanted[k])
    pytest.fail(f"found {repr(found)[:1_000]}\nand not {repr(wanted)[:1_000]}")


# What a drawing is made of, with a label as the only thing that varies. Of a
# label only these characters are let by as they are, so one that was to be
# written by its number and was not is no line of a drawing. A node of Mermaid
# has none of those numbers, for what they give is read once more there. The one
# that is there is that of a comma, in words of the package.
PLAIN = r"(?:[A-Za-z0-9 ]|<br/>)*"
CUT = r"(?: done#44; rows cut)?"
MERMAID = r"(?:[A-Za-z0-9 ]|#[0-9]+;|<br/>)*"
DOT = r"(?:[A-Za-z0-9 ]|&#[0-9]+;|\\\\|\\n)*"
MERMAID_LINES = {
    "state": rf's(?P<node>\d+)\(\["(?P<label>{PLAIN})"\]\)',
    "moved": rf's(?P<left>\d+) (?P<style>-->|-\.->)\|"(?P<label>{MERMAID})"\| s(?P<reached>\d+)',
    "stayed": rf'e(?P<node>\d+)\["(?P<label>{PLAIN}{CUT})"\](?P<failed>:::failed)?',
    "beside": rf's(?P<left>\d+) -\.-(?:\|"(?P<label>{MERMAID})"\|)? e(?P<node>\d+)',
    "left out": rf'out\["(?P<label>{PLAIN})"\]',
}
# The rules of Mermaid 11.7.0 and 12.2.0 that do not look at the place a parser
# is at but at a whole line, or at the whole text, and so into the quotes of a
# label: that of the lexer for a direction, the one that tells a diagram of the
# kind C4, those that take the last `;` from a line, and that of a comment.
MERMAID_LOOKS_FOR = [
    r"direction\s+(?:TB|BT|RL|LR|TD)",
    r"C4Container|C4Component|C4Dynamic|C4Deployment",
    r"(?:style|classDef).*:\S*#.*;",
    r"%%",
]
DOT_LINES = {
    "state": rf's(?P<node>\d+) \[label="(?P<label>{DOT})"\];',
    "moved": r"s(?P<left>\d+) -> s(?P<reached>\d+) "
    rf'\[style=(?P<style>solid|dashed), label="(?P<label>{DOT})"\];',
    "stayed": r"e(?P<node>\d+) \[shape=box, color=(?:black|(?P<failed>red)), "
    rf'label="(?P<label>{DOT})"\];',
    "beside": r"s(?P<left>\d+) -> e(?P<node>\d+) \[style=dotted, dir=none\];",
    "left out": rf'out \[shape=box, label="(?P<label>{DOT})"\];',
}


def mermaid_label(text):
    def character(number):
        # Mermaid has these for marks of its own.
        assert number[1] not in ("64258", "182")
        return chr(int(number[1]))

    return [re.sub(r"#(\d+);", character, line) for line in text.split("<br/>")]


def dot_label(text):
    def character(part):
        if part[1] is None:
            return {r"\\": "\\", r"\n": "\n"}[part[0]]
        # Graphviz takes the first for the start of an escape and makes no
        # UTF-8 of the others.
        number = int(part[1])
        assert number not in (0x5C, 0x7FF) and number <= 0xFFFF
        return chr(number)

    return re.sub(r"&#(\d+);|\\.", character, text).split("\n")


def read_back(drawing, kinds, label, moves_by):
    """The states with their labels, the events as (place, label, left,
    reached, whether it is marked as failed), and what is said of the rest."""
    states, events, boxes, left_out = {}, {}, {}, []
    for line in drawing:
        (kind, found), *more = [
            (kind, match) for kind, each in kinds.items() if (match := re.fullmatch(each, line))
        ] or [(None, None)]
        assert kind is not None and not more, line[:1_000]
        if kind == "state":
            assert found["node"] not in states
            states[found["node"]] = label(found["label"])
        elif kind == "stayed":
            assert found["node"] not in boxes
            boxes[found["node"]] = (label(found["label"]), found["failed"] is not None)
        elif kind == "left out":
            left_out.append(label(found["label"]))
        elif kind == "beside":
            said, failed = boxes.pop(found["node"])
            if found.groupdict().get("label") is not None:
                said += label(found["label"])
            left = int(found["left"])
            assert said[0] == f"event {found['node']}"
            assert found["node"] not in events
            events[found["node"]] = (said, left, left, failed)
        else:
            said = label(found["label"])
            place = said[0].split()[1]
            assert place not in events
            assert (found["style"] == moves_by) == said[2].startswith("sql")
            events[place] = (said, int(found["left"]), int(found["reached"]), False)
    assert not boxes and len(left_out) <= 1
    ends = {str(state) for _, left, reached, _ in events.values() for state in (left, reached)}
    assert ends <= set(states)
    return (
        {int(number): said for number, said in states.items()},
        [(int(place), *events[place]) for place in sorted(events, key=int)],
        left_out,
    )


def drawings(record, **options):
    """What each of the two drawings of a record says."""
    mermaid, dot = record.to_mermaid(**options), record.to_dot(**options)
    # Nothing in it depends on how it is written to a file.
    assert mermaid.isascii() and dot.isascii()
    for rule in MERMAID_LOOKS_FOR:
        assert (found := re.search(rule, mermaid)) is None, (rule, found[0][:100])
    first, *lines, colour, end = mermaid.split("\n")
    assert (first, end) == ("flowchart TD", "")
    assert colour == "    classDef failed stroke:#c00,stroke-width:3px"
    assert all(line.startswith("    ") for line in lines)
    one = read_back([line[4:] for line in lines], MERMAID_LINES, mermaid_label, "-->")
    first, *lines, last, end = dot.split("\n")
    assert (first, last, end) == ("digraph record {", "}", "")
    assert all(line.startswith("    ") for line in lines)
    return one, read_back([line[4:] for line in lines], DOT_LINES, dot_label, "solid")


def in_a_label(text, most):
    """A text as a label has it."""
    line = " ".join(text.split())
    cut = len(line) > most
    line = line[:most].rstrip() if cut else line
    shown = (c if c.isprintable() else ascii(c)[1:-1] for c in line)
    return "".join(shown) + ("\u2026" if cut else "")


def assert_drawn(record, most=60):
    """Every state and every event of the dictionary is once in each drawing,
    with what it says of it."""
    data = record.to_dict()
    origins = {"start": ["start"], "statement": [], "elsewhere": ["from elsewhere"]}
    wanted_states = {
        one["number"]: [f"state {one['number']}", *origins[one["origin"]]]
        for one in data["states"]
    }
    wanted = []
    for place, event in enumerate(data["events"], 1):
        said = [f"event {place}", f"episode {event['episode']}"]
        if event["kind"] == "sql":
            given = "sql with parameters " if event["has_params"] else "sql "
            cut = ", rows cut" if event["finished"] is False else ""
            said.append(given + event["ended"] + cut)
            text = event["statement"]
            said.append("no text" if text is None else in_a_label(text, most))
            if event["error"] is not None:
                name, message = event["error"], event["message"]
                error = [in_a_label(name, most)]
                error += [] if event["code"] is None else [str(event["code"])]
                error += [] if message is None else [in_a_label(message, most)]
                said.append(" ".join(error))
        elif event["kind"] == "branch":
            said.append(f"branch makes episode {event['branch']}")
        else:
            said.append(event["kind"])
        failed = event["ended"] not in (None, "done")
        said = [line for line in said if line]
        wanted.append((place, said, event["left"], event["reached"], failed))
    count = data["left_out"]
    left_out = [[f"{count} event{'s' if count > 1 else ''} left out"]] if count else []
    mermaid, dot = drawings(record, **({} if most == 60 else {"max_text": most}))
    # The characters each cannot have by their numbers are there as escapes.
    for drawing, cannot in (
        (mermaid, "[\ufb02\xb6]"),
        (dot, "[\u07ff\U00010000-\U0010ffff]"),
    ):
        events = [
            (place, [re.sub(cannot, escape, line) for line in said], *rest)
            for place, said, *rest in wanted
        ]
        assert_same(drawing, (wanted_states, events, left_out))


def escape(found):
    return ascii(found[0])[1:-1]


# ---------------------------------------------------------------------------
# Generated histories, against a model.

NUMBERS = st.integers(min_value=0, max_value=2**16)
# A statement, its parameters, how it ends and with which code.
STATEMENTS = [
    ("UPDATE t SET v = v + 1 WHERE id = 1", None, "done", None),
    ("UPDATE t SET v = v + ? WHERE id < ?", (1, 9), "done", None),
    ("INSERT INTO t(pad) VALUES (zeroblob(:n)) RETURNING id", {"n": 9_000}, "done", None),
    ("DELETE FROM t WHERE id > 25", None, "done", None),
    # It writes what is there, or nothing.
    ("UPDATE t SET pad = pad", None, "done", None),
    ("DELETE FROM t WHERE id < 0", (), "done", None),
    (COUNT, None, "done", None),
    ("DROP TABLE t", None, "refused", sqlite3.SQLITE_AUTH),
    ("SELEC", None, "error", sqlite3.SQLITE_ERROR),
    ("INSERT INTO t(id) SELECT 1 FROM t", None, "error", sqlite3.SQLITE_CONSTRAINT),
    (None, None, "error", None),
]
OPS = st.one_of(
    st.tuples(st.just("sql"), st.integers(0, len(STATEMENTS) - 1)),
    st.tuples(st.just("sql"), st.integers(0, 3)),
    st.tuples(st.sampled_from(["reset", "branch", "checkpoint", "aside", "promote"]), NUMBERS),
    st.tuples(st.just("rewind"), NUMBERS),
)


class Model:
    """What the record should say. A version has a number that is never used
    again, and the model says by it which state a snapshot is."""

    def __init__(self, version, most):
        self.most = most
        self.number = {version: 1}
        self.states = [(1, None, "start")]
        self.episodes = [(1, None, 1)]
        self.events = []
        self.left_out = 0

    def event(self, kind, episode, left, reached, *said):
        """Whether the event was kept."""
        if len(self.events) == self.most:
            self.left_out += 1
            return False
        parent = self.number[left]
        if reached not in self.number:
            self.number[reached] = len(self.number) + 1
            came = (parent, "statement") if kind == "sql" else (None, "elsewhere")
            self.states.append((self.number[reached], *came))
        branch = None
        if kind == "branch":
            branch = len(self.episodes) + 1
            self.episodes.append((branch, episode, parent))
        self.events.append((kind, episode, parent, self.number[reached], branch, *said))
        return True


@settings(max_examples=300, deadline=None)
@given(
    before=st.lists(OPS, max_size=5),
    history=st.lists(st.tuples(NUMBERS, OPS), min_size=1, max_size=40),
    most=st.one_of(st.integers(0, 45), st.just(10_000)),
)
def test_a_record_says_what_a_model_of_the_history_says(before, history, most):
    env = Environment.loads(IMAGE)
    fresh = iter(range(1, 10_000))
    # Every snapshot the test holds, with its version: the base and what was
    # taken since. What is not in here is let go of as the episodes move.
    kept = [(0, env.base)]
    players = [[env.episode(), 0, 1]]  # an episode, its version, its number
    model = None

    def step(player, op, arg):
        episode, version, number = player
        if op == "sql":
            text, params, ended, code = STATEMENTS[arg]
            here = episode.checkpoint()
            try:
                episode.sql(text, params)
            except (forklite.SqliteError, TypeError):
                assert ended != "done"
            else:
                assert ended == "done"
            if not episode.checkpoint().same_as(here):
                player[1] = next(fresh)
            if model:
                said = (text, bool(params), ended, code, text is not None)
                model.event("sql", number, version, player[1], *said)
        elif op == "checkpoint":
            kept.append((version, episode.checkpoint()))
        elif op == "aside":
            # The program goes on from a snapshot by itself.
            made = kept[arg % len(kept)][1].execute("UPDATE t SET v = v - 1 WHERE id = 2")
            kept.append((next(fresh), made))
        elif op == "promote":
            # The same version, in another object of Python.
            which, snapshot = kept[arg % len(kept)]
            env.database.promote(snapshot)
            kept.append((which, env.database.head))
        elif op == "branch":
            branch = episode.branch()
            if model is None:
                return
            made = model.event("branch", number, version, version, *(None,) * 5)
            players.append([branch, version, model.episodes[-1][0] if made else None])
        else:
            which, snapshot = (0, env.base) if op == "reset" else kept[arg % len(kept)]
            getattr(episode, op)(*(() if op == "reset" else (snapshot,)))
            player[1] = which
            if model:
                model.event(op, number, version, which, *(None,) * 5)

    for op, arg in before:
        step(players[0], op, arg)
    record = players[0][0].record(max_events=most)
    model = Model(players[0][1], most)
    for which, (op, arg) in history:
        step(players[which % len(players)], op, arg)
        assert record.left_out == model.left_out
    assert_whole(record)
    assert states(record) == model.states
    data = record.to_dict()
    assert [tuple(one.values()) for one in data["states"]] == model.states
    assert [tuple(one.values()) for one in data["episodes"]] == model.episodes
    assert (len(data["events"]), data["left_out"]) == (len(model.events), model.left_out)
    assert_drawn(record)
    assert [(one.number, one.parent, one.state) for one in record.episodes] == model.episodes
    names = ("statement", "has_params", "ended", "code", "counted")
    found = [
        (event.kind, event.episode, event.left, event.reached, event.branch)
        + tuple(getattr(event, name) for name in names)
        for event in record.events
    ]
    assert found == model.events
    # Where nothing was left out, the last thing an episode did says where it
    # is, and what it was at each time is where it had come to.
    at = {one.number: one.state for one in record.episodes}
    for event in record.events:
        assert event.left == at[event.episode]
        at[event.episode] = event.reached
    if not record.left_out:
        assert {number: model.number[version] for _, version, number in players} == at


# ---------------------------------------------------------------------------
# What the record is.


def test_nothing_is_recorded_unless_it_is_asked_for():
    env = Environment.loads(IMAGE)
    episode = env.episode()
    episode.sql("DELETE FROM t WHERE id = 1")
    before = episode.checkpoint()
    early = episode.branch()
    record = episode.record()
    assert type(record) is Record
    assert states(record) == [(1, None, "start")] and record.events == ()
    assert [fields(one) for one in record.episodes] == [{"number": 1, "parent": None, "state": 1}]
    # The branch that was there, what it does and an episode of its own.
    early.sql("DELETE FROM t WHERE id = 2")
    early.branch().sql(COUNT)
    env.episode().sql(COUNT)
    assert record.events == () and record.left_out == 0
    # Where the record began is a state it knows, and the base is not.
    episode.sql("DELETE FROM t WHERE id = 3")
    episode.rewind(before)
    episode.reset()
    episode.rewind(early.checkpoint())
    assert moves(record) == [("sql", 1, 1, 2), ("rewind", 1, 2, 1), ("reset", 1, 1, 3)] + [
        ("rewind", 1, 3, 4)
    ]
    assert states(record)[1:] == [(2, 1, "statement"), (3, None, "elsewhere")] + [
        (4, None, "elsewhere")
    ]


def test_an_episode_has_one_record():
    env = Environment.loads(IMAGE)
    episode = env.episode()
    record = episode.record(max_events=2)
    assert episode.record() is record and episode.record(max_events=9) is record
    branch = episode.branch()
    assert branch.record() is record
    for _ in range(3):
        episode.sql(COUNT)
    # It goes on with the bound it was made with.
    assert (len(record.events), record.left_out) == (2, 2)
    assert env.episode().record() is not record
    for wrong, error in ((-1, ValueError), (1.0, TypeError), ("3", TypeError), (None, TypeError)):
        for one in (env.episode(), episode):
            with pytest.raises(error):
                one.record(max_events=wrong)
    with pytest.raises(TypeError):
        episode.record(5)
    none = env.episode().record(max_events=0)
    assert (none.events, len(none.states), len(none.episodes)) == ((), 1, 1)


def test_a_branch_is_an_episode_of_the_record():
    episode = Environment.loads(IMAGE).episode()
    record = episode.record()
    episode.sql("DELETE FROM t WHERE id = 1")
    one = episode.branch()
    episode.sql("DELETE FROM t WHERE id = 2")
    one.sql("DELETE FROM t WHERE id = 3")
    one.branch().sql(COUNT)
    one.reset()
    assert [tuple(fields(each).values()) for each in record.episodes] == [
        (1, None, 1),
        (2, 1, 2),
        (3, 2, 4),
    ]
    assert states(record) == [
        (1, None, "start"),
        (2, 1, "statement"),
        (3, 2, "statement"),
        (4, 2, "statement"),
    ]
    assert moves(record) == [
        ("sql", 1, 1, 2),
        ("branch", 1, 2, 2),
        ("sql", 1, 2, 3),
        ("sql", 2, 2, 4),
        ("branch", 2, 4, 4),
        ("sql", 3, 4, 4),
        ("reset", 2, 4, 1),
    ]
    assert [event.branch for event in record.events if event.kind == "branch"] == [2, 3]


def test_a_rewind_that_is_refused_is_no_event():
    episode = Environment.loads(IMAGE).episode()
    record = episode.record()
    with pytest.raises(ValueError):
        episode.rewind(Environment.loads(IMAGE).base)
    with pytest.raises(TypeError):
        episode.rewind(None)
    assert record.events == () and len(record.states) == 1


def test_what_a_record_gives_cannot_be_set_and_is_short_to_print():
    episode = Environment.loads(IMAGE).episode()
    record = episode.record()
    long = "SELECT '" + "x" * 100_000 + "'"
    episode.sql(long)
    with pytest.raises(forklite.SqliteError):
        episode.sql("SELEC " + long)
    episode.branch()
    assert record.events[0].statement == long
    assert record.events[1].message and len(record.events[1].message) > 0
    entries = [*record.episodes, *record.states, *record.events]
    for entry in entries:
        for name in fields(entry):
            with pytest.raises(AttributeError):
                setattr(entry, name, 1)
        with pytest.raises(AttributeError):
            entry.other = 1
        assert len(repr(entry)) < 500 and repr(entry).startswith(type(entry).__name__ + "(")
    assert "kind='sql', episode=1, left=1, reached=1" in repr(entries[3])
    assert repr(record) == "Record(episodes=2, states=1, events=3, left_out=0)"
    for name in ("episodes", "states", "events", "left_out", "other"):
        with pytest.raises(AttributeError):
            setattr(record, name, ())


# ---------------------------------------------------------------------------
# The record as data and as a drawing.


def an_episode_of_each_kind_of_event():
    """A record with a room for ten events, and an eleventh."""
    env = Environment.loads(IMAGE)
    episode = env.episode()
    record = episode.record(max_events=10)
    start = episode.checkpoint()
    aside = env.base.execute("DELETE FROM t WHERE id = 9")
    episode.sql("DELETE FROM t\n  WHERE id < 3")
    episode.sql("SELECT ? < 2", (1,))
    with pytest.raises(forklite.SqliteError):
        episode.sql("DROP TABLE t")
    with pytest.raises(TypeError):
        episode.sql(None)
    branch = episode.branch()
    branch.sql("UPDATE t SET v = 'a\\n'")
    episode.rewind(start)
    episode.rewind(start)
    episode.rewind(aside)
    episode.reset()
    episode.sql(COUNT)
    return record


AS_MERMAID = """\
flowchart TD
    s1(["state 1<br/>start"])
    s2(["state 2"])
    s3(["state 3"])
    s4(["state 4<br/>from elsewhere"])
    s1 -->|"event 1<br/>episode 1<br/>sql done<br/>DELETE FROM t WHERE id #60; 3"| s2
    e2["event 2<br/>episode 1<br/>sql with parameters done"]
    s2 -.-|"SELECT #63; #60; 2"| e2
    e3["event 3<br/>episode 1<br/>sql refused"]:::failed
    s2 -.-|"DROP TABLE t<br/>SqliteError 23 MESSAGE"| e3
    e4["event 4<br/>episode 1<br/>sql error"]:::failed
    s2 -.-|"no text<br/>TypeError OTHER"| e4
    e5["event 5<br/>episode 1<br/>branch makes episode 2"]
    s2 -.- e5
    s2 -->|"event 6<br/>episode 2<br/>sql done<br/>UPDATE t SET v #61; #39;a#92;n#39;"| s3
    s2 -.->|"event 7<br/>episode 1<br/>rewind"| s1
    e8["event 8<br/>episode 1<br/>rewind"]
    s1 -.- e8
    s1 -.->|"event 9<br/>episode 1<br/>rewind"| s4
    s4 -.->|"event 10<br/>episode 1<br/>reset"| s1
    out["1 event left out"]
    classDef failed stroke:#c00,stroke-width:3px
"""

AS_DOT = r"""digraph record {
    s1 [label="state 1\nstart"];
    s2 [label="state 2"];
    s3 [label="state 3"];
    s4 [label="state 4\nfrom elsewhere"];
    s1 -> s2 [style=solid, label="event 1\nepisode 1\nsql done\nDELETE FROM t WHERE id &#60; 3"];
    e2 [shape=box, color=black, label="event 2\nepisode 1\nsql with parameters done\nSELECT &#63; &#60; 2"];
    s2 -> e2 [style=dotted, dir=none];
    e3 [shape=box, color=red, label="event 3\nepisode 1\nsql refused\nDROP TABLE t\nSqliteError 23 MESSAGE"];
    s2 -> e3 [style=dotted, dir=none];
    e4 [shape=box, color=red, label="event 4\nepisode 1\nsql error\nno text\nTypeError OTHER"];
    s2 -> e4 [style=dotted, dir=none];
    e5 [shape=box, color=black, label="event 5\nepisode 1\nbranch makes episode 2"];
    s2 -> e5 [style=dotted, dir=none];
    s2 -> s3 [style=solid, label="event 6\nepisode 2\nsql done\nUPDATE t SET v &#61; &#39;a\\n&#39;"];
    s2 -> s1 [style=dashed, label="event 7\nepisode 1\nrewind"];
    e8 [shape=box, color=black, label="event 8\nepisode 1\nrewind"];
    s1 -> e8 [style=dotted, dir=none];
    s1 -> s4 [style=dashed, label="event 9\nepisode 1\nrewind"];
    s4 -> s1 [style=dashed, label="event 10\nepisode 1\nreset"];
    out [shape=box, label="1 event left out"];
}
"""


def test_each_kind_of_event_is_drawn_as_it_is_written_here():
    record = an_episode_of_each_kind_of_event()
    messages = [event.message for event in record.events if event.message is not None]
    # Drawn whole: the message of a refusal is longer than what is shown of one.
    most = 200
    assert len(messages) == 2 and all(len(" ".join(one.split())) <= most for one in messages)
    for drawn, wanted, number in (
        (record.to_mermaid(max_text=most), AS_MERMAID, "#{};"),
        (record.to_dot(max_text=most), AS_DOT, "&#{};"),
    ):
        for message, name in zip(messages, ("MESSAGE", "OTHER")):
            written = re.sub("[^A-Za-z0-9 ]", lambda one: number.format(ord(one[0])), message)
            wanted = wanted.replace(name, written)
        assert drawn.split("\n") == wanted.split("\n")
    assert_drawn(record)


def test_the_dictionary_is_new_each_time_and_of_plain_types():
    record = an_episode_of_each_kind_of_event()

    def types(value):
        yield type(value)
        if isinstance(value, (dict, list)):
            for each in value.values() if isinstance(value, dict) else value:
                yield from types(each)

    data = record.to_dict()
    assert list(data) == ["format", "episodes", "states", "events", "left_out"]
    assert (data["format"], data["left_out"]) == (1, 1)
    assert set(types(data)) == {dict, list, str, int, float, bool, type(None)}
    for name, cls in (
        ("episodes", forklite.env.RecordedEpisode),
        ("states", forklite.env.RecordedState),
        ("events", forklite.env.RecordedEvent),
    ):
        public = {name for name in vars(cls) if not name.startswith("_")}
        assert data[name] and all(set(one) == public for one in data[name])
    whole, drawn = json.dumps(data), record.to_mermaid()
    data["events"][0]["statement"] = "another"
    del data["states"][1:], data["episodes"][0]["number"]
    assert_same([json.dumps(record.to_dict()), record.to_mermaid()], [whole, drawn])


@pytest.mark.parametrize("method", ["to_mermaid", "to_dot"])
def test_a_label_shows_no_more_of_a_text_than_it_is_told(method):
    episode = Environment.loads(IMAGE).episode()
    record = episode.record()
    draw = getattr(record, method)
    which = ["to_mermaid", "to_dot"].index(method)

    def shown(most):
        ((_, said, *_),) = drawings(record, max_text=most)[which][1]
        return said[3]

    episode.sql("SELECT  12345,\n\t 'abc'  ")
    line = "SELECT 12345, 'abc'"
    for most in range(len(line)):
        assert shown(most) == line[:most].rstrip() + "\u2026"
    for most in (len(line), len(line) + 1, 2**70):
        assert shown(most) == line
    # The message and the name of the class of an error as well.
    here = episode.checkpoint()
    kind = type("E" * 500, (Exception,), {})
    for error in (kind(), forklite.SqliteError("m" * 500)):
        episode._current = Stand(here, error=error)
        with pytest.raises(type(error)):
            episode.sql("SELECT '" + "x" * 1_000_000 + "'")
    drawn = draw()
    assert max(map(len, drawn.split("\n"))) < 400
    assert "x" * 52 in drawn and "x" * 53 not in drawn
    assert all(one * 60 in drawn and one * 61 not in drawn for one in "Em")
    assert "x" * 1_000_000 in draw(max_text=2_000_000)
    assert len(record.to_dict()["events"][1]["statement"]) > 1_000_000
    for wrong, error in ((-1, ValueError), (1.0, TypeError), ("3", TypeError), (None, TypeError)):
        with pytest.raises(error):
            draw(max_text=wrong)
    with pytest.raises(TypeError):
        draw(5)


# What ends a label, a line, a node or the drawing in one of the formats, or
# means something to what reads a label after that.
HOSTILE = [
    'a"] --> x["b',
    'a"| s9\n    s9 -->|"b',
    'a"]; x -> y [label="b',
    "a\\",
    '\\"]; x [label="',
    r"a\nb \l \r \N \G \L \\ \\n",
    "a\nb\r\nc\rd",
    'a"\nclick s1 "javascript:alert(1)"',
    "%%{init: {'securityLevel': 'loose'}}%%",
    "a\n%% b",
    "---\ntitle: a\n---",
    "<script>window.pwned = 1</script>",
    "<img src=x onerror='window.pwned = 1'>",
    "<b>a</b><br/>b<!-- c -->",
    "a&lt;b&#60;c&quot;&",
    "a#quot;b#60;c#35;",
    "\ufb02\xb0\xb060\xb6\xdf \ufb02\xb0lt\xb6\xdf",
    "`a` **b** _c_ ~~d~~ [e](https://example.com) ![f](g)",
    "1. a",
    "- a",
    "# a",
    "> a",
    "    a",
    "a\n===",
    "https://example.com www.example.com a@example.com",
    "fa:fa-bell",
    "$$x^2$$",
    "style a:b#c;d",
    "classDef a:b#c;d;",
    "class s1 failed; style s1 fill:red; end; subgraph",
    "INSERT INTO t(v) VALUES ('wind direction LR')",
    "direction LR",
    "a direction\n\t TB direction BT xdirection RLx direction direction TD",
    "SELECT * FROM C4Container, C4Component, xC4Dynamicx, C4Deployment",
    "C4Context",
    "accTitle x accDescr x click s1 call x href x linkStyle 0 graph TD flowchart",
    "}} }",
    "a]) (b) {c} |d| /e/",
    "\0\x01\x1b[31m\x7f\x85\xa0\xad",
    "a\u2028b\u2029c\u200bd\ufeff",
    "\u202eabc\u2066",
    "\ud800",
    "a\udfffb",
    "\uffff\ue000\U0010ffff",
    "\xe7\xe3o \u0301 \u07ff \u6f22\u5b57 \U0001f600",
    "x" * 100_000,
    '"' * 100_000,
    " " * 100_000,
    "",
]


def record_of(texts):
    """A record that has each text as a statement that failed, in what an
    exception said and, where Python lets it, in the name of its class."""
    episode = Environment.loads(IMAGE).episode()
    record = episode.record()
    here = episode.checkpoint()
    for text in texts:
        error = forklite.SqliteError(text)
        try:
            error = type(text, (Exception,), {})()
        except (ValueError, UnicodeEncodeError):
            pass
        for sent in (forklite.SqliteError(text), error):
            episode._current = Stand(here, error=sent)
            with pytest.raises(type(sent)):
                episode.sql(text)
    return record


@pytest.mark.parametrize("text", HOSTILE, ids=range(len(HOSTILE)))
def test_no_text_gets_out_of_its_label(text):
    record = record_of([text])
    (event, other) = record.to_dict()["events"]
    assert_same([event["statement"], other["statement"], event["message"]], [text] * 3)
    assert other["error"] == text or not text.isprintable() or not text
    assert_whole(record)
    for most in (60, 0, 3, 100_000):
        assert_drawn(record, most)


# Of these, a few in a row, and cut at any place.
PIECES = st.one_of(
    st.sampled_from([text for text in HOSTILE if len(text) < 1_000]),
    st.sampled_from(["direction", " ", "LR", "TB", "TD", "C4", "Container", "Dynamic", "style"]),
    st.sampled_from(list("\"\\#&;%{}[]()<>|`*_~$:-=./'!@\n\r\t\0nlrNGL019xa ")),
    st.characters(),
    st.characters(categories=["Cs", "Cc", "Cf", "Zs", "Zl", "Zp", "Co", "Cn"]),
)
TEXTS = st.lists(PIECES, max_size=8).map("".join)
PAIR = re.compile("[\ud800-\udbff][\udc00-\udfff]")


@settings(max_examples=300, deadline=None)
@given(texts=st.lists(TEXTS, min_size=1, max_size=4), most=st.integers(0, 80))
def test_no_text_that_is_drawn_at_random_gets_out_of_its_label(texts, most):
    record = record_of(texts)
    data = record.to_dict()
    assert [one["statement"] for one in data["events"]] == [one for one in texts for _ in "ab"]
    # JSON has one way to write the two halves of a pair and the character.
    if not any(PAIR.search(text) for text in texts):
        assert_same(json.loads(json.dumps(data)), data)
    assert_same(json.loads(json.dumps(data, ensure_ascii=False)), data)
    assert_drawn(record, most)


def test_a_statement_of_a_class_of_its_own_is_kept_as_a_text():
    class Text(str):
        __slots__ = ("more",)

        def __str__(self):
            return "another"

    episode = Environment.loads(IMAGE).episode()
    record = episode.record()
    episode.sql(Text(COUNT))
    (event,) = record.events
    assert type(event.statement) is str and event.statement == COUNT


# ---------------------------------------------------------------------------
# How a statement ends.

# It has no end of its own, so that no machine is fast enough for it.
TOO_LONG = (
    "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c) SELECT count(*) FROM c"
)
TOO_MUCH = (
    "INSERT INTO t(pad) WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c "
    "WHERE n < 200) SELECT hex(zeroblob(2000)) FROM c"
)
SQLITE = "SqliteError"
# A statement and its parameters, and of its event: how it ended, the class of
# the error, the code, and whether SQLite had it.
ENDS = [
    (COUNT, None, "done", None, None, True),
    ("SELECT ?", (1,), "done", None, None, True),
    ("DELETE FROM t WHERE id = 1", None, "done", None, None, True),
    ("DROP TABLE t", None, "refused", SQLITE, sqlite3.SQLITE_AUTH, True),
    ("DROP TABLE t", (1,), "refused", SQLITE, sqlite3.SQLITE_AUTH, True),
    ("SAVEPOINT s", None, "refused", SQLITE, sqlite3.SQLITE_AUTH, True),
    # Refused with the code of a misspelt one.
    ("SELECT load_extension('x')", None, "refused", SQLITE, sqlite3.SQLITE_ERROR, True),
    (TOO_LONG, None, "deadline", SQLITE, sqlite3.SQLITE_INTERRUPT, True),
    (TOO_MUCH, None, "quota", SQLITE, sqlite3.SQLITE_FULL, True),
    ("SELECT id FROM t", None, "limit", "LimitError", None, True),
    ("DELETE FROM t RETURNING id", None, "limit", "LimitError", None, True),
    ("SELECT zeroblob(5000)", None, "limit", "LimitError", None, True),
    ("SELEC", None, "error", SQLITE, sqlite3.SQLITE_ERROR, True),
    ("INSERT INTO t(u) VALUES (5)", None, "error", SQLITE, sqlite3.SQLITE_CONSTRAINT, True),
    ("INSERT INTO t(u) VALUES (?)", (5,), "error", SQLITE, sqlite3.SQLITE_CONSTRAINT, True),
    ("SELECT 1; SELECT 2", None, "error", SQLITE, None, True),
    ("", None, "error", SQLITE, None, True),
    ("SELECT ?", None, "error", "ValueError", None, True),
    ("SELECT ?", (1, 2), "error", "ValueError", None, True),
    ("SELECT :a", {"b": 1}, "error", "ValueError", None, True),
    ("SELECT 1\0", None, "error", "ValueError", None, False),
    ("SELECT '\ud800'", None, "error", "UnicodeEncodeError", None, False),
    ("SELECT ?", (object(),), "error", "TypeError", None, False),
    ("SELECT ?", (2**70,), "error", "OverflowError", None, False),
    ("SELECT ?", 7, "error", "TypeError", None, False),
    (b"SELECT 1", None, "error", "TypeError", None, False),
    (None, None, "error", "TypeError", None, False),
]
# With the short deadline only for the statement that is to meet it: another
# could be over it too, on a machine that is busy.
BOUNDS = {"quota_pages": 64, "max_rows": 5, "max_bytes": 4_000}
GROUPS = [
    ({**BOUNDS, "deadline": 0.3}, [each for each in ENDS if each[2] == "deadline"]),
    ({**BOUNDS, "deadline": 600.0}, [each for each in ENDS if each[2] != "deadline"]),
]


@pytest.mark.parametrize(("options", "ends"), GROUPS, ids=["deadline", "others"])
def test_each_way_a_statement_ends_is_told_and_adds_up_to_the_stats(options, ends):
    env = Environment.loads(IMAGE, **options)
    episode = env.episode()
    record = episode.record()
    for sql, params, ended, error, code, counted in ends:
        raised = None
        try:
            episode.sql(sql, params)
        except Exception as why:
            raised = why
        event = record.events[-1]
        assert event.statement == (sql if isinstance(sql, str) else None)
        assert (event.ended, event.error, event.code) == (ended, error, code), sql
        assert event.counted is counted and event.has_params is (params is not None), sql
        assert (raised is None) == (ended == "done")
        if raised is not None:
            assert type(raised).__name__ == error and getattr(raised, "code", None) == code
            assert event.message == (str(raised) if params is None else None), sql
            assert event.reached == event.left
    assert len(record.events) == len(ends) > 0
    stats = episode.stats()
    assert sum(event.counted for event in record.events) == stats["statements"]
    assert [event.ended for event in record.events].count("refused") == stats["refused"]
    # And each that failed is marked, whatever it failed of.
    assert_drawn(record)
    for _, drawn, _ in drawings(record):
        assert [failed for *_, failed in drawn] == [each[2] != "done" for each in ends]
    seconds = [event.seconds for event in record.events]
    assert all(type(each) is float and each >= 0 for each in seconds)
    assert sum(seconds) == pytest.approx(stats["sql_seconds"])
    assert_whole(record)


def test_a_code_is_over_a_bound_only_where_there_is_that_bound():
    for code, option in ((sqlite3.SQLITE_INTERRUPT, "deadline"), (sqlite3.SQLITE_FULL, "quota")):
        for bound in (True, False):
            # The one bound, or only the other.
            timed = (option == "deadline") == bound
            options = {"deadline": 30.0 if timed else None, "quota_pages": None if timed else 99}
            episode = Environment.loads(IMAGE, **options).episode()
            record = episode.record()
            here = episode.checkpoint()
            error = forklite.SqliteError("said")
            error.code = code
            episode._current = Stand(here, error=error)
            with pytest.raises(forklite.SqliteError):
                episode.sql(COUNT)
            assert record.events[0].ended == (option if bound else "error")


def test_an_exception_that_is_not_of_the_package_has_no_message_in_a_record():
    class Sent(Exception):
        def __str__(self):
            raise AssertionError("code of the program ran")

    episode = Environment.loads(IMAGE).episode()
    record = episode.record()
    for error in (Sent("said"), KeyboardInterrupt("said")):
        episode._current = Stand(episode.checkpoint(), error=error)
        with pytest.raises(type(error)):
            episode.sql(COUNT)
        episode._current = episode._current.snapshot
        event = record.events[-1]
        told = (event.ended, event.error, event.code, event.message)
        assert told == ("error", type(error).__name__, None, None)


SECRET = "S3cr3t"


def test_nothing_of_a_parameter_is_in_a_record():
    env = Environment.loads(IMAGE, policy="dml_ddl", max_bytes=1_000)
    episode = env.episode()
    episode.sql("CREATE TABLE n(v)")
    says = "SELECT RAISE(ABORT, 'no ' || new.v)"
    episode.sql(f"CREATE TRIGGER no BEFORE INSERT ON n BEGIN {says}; END")
    record = episode.record()
    told = []
    statements = [
        ("SELECT json_extract('{}', ?)", (SECRET,)),
        ("SELECT json_extract('{}', :a)", {"a": SECRET}),
        ("INSERT INTO n VALUES (?)", (SECRET,)),
        ("INSERT INTO n VALUES (?)", [SECRET]),
        ("SELECT ?", (SECRET, 7_654_321)),
        ("SELECT :a", {SECRET: 7_654_321}),
        ("SELECT ?", ("\ud800" + SECRET,)),
        ("SELECT ?", SECRET),
        ("SELECT ?", (SECRET,)),
    ]
    for sql, params in statements:
        try:
            episode.sql(sql, params)
        except Exception as error:
            told.append(SECRET in str(error))
    # The messages do hold it, or the test would show nothing.
    assert told.count(True) >= 4
    text = json.dumps(everything(record)) + "".join(map(repr, record.events))
    assert SECRET not in text and "7654321" not in text and "7_654_321" not in text
    assert all(event.has_params and event.message is None for event in record.events)
    # The error is what a message is not needed for.
    assert record.events[0].error == SQLITE and record.events[0].code == sqlite3.SQLITE_ERROR
    # Written in the statement, it is there: in the text and in the message.
    for empty in (None, (), [], {}):
        with pytest.raises(forklite.SqliteError):
            episode.sql(f"SELECT json_extract('{{}}', '{SECRET}')", empty)
        event = record.events[-1]
        assert event.has_params is False
        assert SECRET in event.statement and SECRET in event.message


# ---------------------------------------------------------------------------
# What a record holds, and what it does not.


def test_a_record_keeps_no_snapshot_no_episode_and_no_page():
    env = Environment.loads(IMAGE)
    episode = env.episode()
    # The first statement opens the connection that serves the others.
    episode.sql(COUNT)

    def live():
        gc.collect()
        stats = env.database.stats()
        return stats["live_pages"], stats["live_nodes"], stats["live_forks"]

    before = live()
    record = episode.record()
    for number in range(40):
        branch = episode.branch()
        branch.sql("INSERT INTO t(pad) VALUES (zeroblob(?))", (100_000,))
        with pytest.raises(forklite.SqliteError):
            branch.sql("DROP TABLE t")
        episode.sql("INSERT INTO t(pad) VALUES (zeroblob(100000))")
        episode.rewind(branch.checkpoint())
    assert live()[0] > before[0] + 500
    del branch
    episode.reset()
    # What is made of it keeps no more than it does.
    made = record.to_dict(), record.to_mermaid(), record.to_dot()
    assert live() == before
    assert (len(record.states), len(record.episodes)) == (81, 41)
    del episode
    # Of this test: those of others can be alive, in a traceback for one.
    found = [one for one in gc.get_objects() if type(one) is Episode]
    assert not [one for one in found if one.environment is env]
    assert live() == before
    # And it is there when the database is not.
    del env, found
    gc.collect()
    assert_whole(record)
    assert_drawn(record)
    assert_same(made, (record.to_dict(), record.to_mermaid(), record.to_dot()))


def test_an_error_is_let_go_of_at_once():
    # With no collection: the frame of `sql` is in the traceback of the error,
    # and a name for the error there would be a cycle.
    episode = Environment.loads(IMAGE).episode()
    record = episode.record()

    def alive():
        # Of this test: those of others can be alive, in a traceback for one.
        errors = [one for one in gc.get_objects() if type(one) is forklite.SqliteError]
        return sum("only_named_here" in str(one) for one in errors)

    gc.collect()
    gc.disable()
    try:
        for _ in range(5):
            with pytest.raises(forklite.SqliteError):
                episode.sql("SELECT only_named_here")
        assert alive() == 0
    finally:
        gc.enable()
    assert len(record.events) == 5


def test_a_version_that_comes_after_one_that_is_gone_is_a_new_state():
    episode = Environment.loads(IMAGE).episode()
    record = episode.record()
    seen, used_again = set(), 0
    for number in range(1, 1_001):
        episode.sql(f"UPDATE t SET v = {number} WHERE id = 1")
        used_again += id(episode.checkpoint()) in seen
        seen.add(id(episode.checkpoint()))
        episode.reset()
    # By `id` some of these would be an old one.
    assert used_again > 0
    assert states(record)[1:] == [(number, 1, "statement") for number in range(2, 1_002)]


def test_a_known_version_is_known_in_another_object():
    env = Environment.loads(IMAGE)
    episode = env.episode()
    record = episode.record()
    episode.sql("DELETE FROM t WHERE id = 1")
    env.database.promote(episode.checkpoint())
    episode.sql(COUNT)
    episode.reset()
    episode.rewind(env.database.head)
    assert record.events[-1].reached == 2 and len(record.states) == 2


@pytest.mark.parametrize("error", [MemoryError, RecursionError])
def test_a_record_that_cannot_go_on_ends_and_the_episode_does_not(monkeypatch, error):
    episode = Environment.loads(IMAGE).episode()
    record = episode.record()
    episode.sql("DELETE FROM t WHERE id = 1")

    def fails(*_):
        raise error

    with monkeypatch.context() as patch:
        patch.setattr(_record, "RecordedEvent", fails)
        assert episode.sql("DELETE FROM t WHERE id = 2 RETURNING id") == [(2,)]
    branch = episode.branch()
    assert branch.sql(COUNT) == [(ROWS - 2,)]
    assert (len(record.events), record.left_out) == (1, 3)
    assert_whole(record)


# ---------------------------------------------------------------------------
# A call does what it does without a record.


@pytest.mark.parametrize(("options", "ends"), GROUPS, ids=["deadline", "others"])
def test_a_call_gives_and_raises_the_same_with_a_record(options, ends):
    plain, noted, full = (Environment.loads(IMAGE, **options).episode() for _ in range(3))
    noted.record()
    full.record(max_events=0)

    def outcome(episode, sql, params):
        try:
            return episode.sql(sql, params)
        except Exception as error:
            return type(error), str(error), getattr(error, "code", None), error.__context__

    for sql, params, *_ in ends:
        wanted = outcome(plain, sql, params)
        for episode in (noted, full):
            assert outcome(episode, sql, params) == wanted, sql
            assert episode.checkpoint().to_bytes() == plain.checkpoint().to_bytes()
            seen, its = plain.stats(), episode.stats()
            assert {**seen, "sql_seconds": 0} == {**its, "sql_seconds": 0}
    assert full.record().left_out == len(ends)


def test_an_exception_that_is_handled_around_a_call_is_none_of_it():
    episode = Environment.loads(IMAGE).episode()
    record = episode.record()
    try:
        raise KeyError("outside")
    except KeyError:
        episode.sql(COUNT)
    assert (record.events[0].ended, record.events[0].error) == ("done", None)


def test_a_subclass_and_its_branches_are_recorded():
    class Twice(Episode):
        def sql(self, statement, params=None):
            super().sql(statement, params)
            return super().sql(statement, params)

    class Always(Episode):
        def __init__(self, environment):
            super().__init__(environment)
            self.record()

    env = Environment.loads(IMAGE)
    episode = Twice(env)
    record = episode.record()
    episode.branch().sql("DELETE FROM t WHERE id = 1")
    assert moves(record) == [("branch", 1, 1, 1), ("sql", 2, 1, 2), ("sql", 2, 2, 2)]
    # One that turns a record on as it is made: its branch is in the first.
    episode = Always(env)
    branch = episode.branch()
    assert branch.record() is episode.record() and len(episode.record().episodes) == 2


def test_the_tasks_of_a_run_and_of_a_map_can_record():
    env = Environment.loads(IMAGE)

    def task(episode, item=3):
        record = episode.record()
        episode.sql("DELETE FROM t WHERE id = ?", (item,))
        return record

    for record in env.run(task, 3):
        assert moves(record) == [("sql", 1, 1, 2)]
    outcomes = env.map(task, [1, 2, 3])
    assert [moves(outcome.value) for outcome in outcomes] == [[("sql", 1, 1, 2)]] * 3


def outcome_of(call, *args):
    """What a call gave or raised, to compare it."""
    try:
        return call(*args)
    except BaseException as error:
        return type(error), error.args, getattr(error, "code", None)


class Asked(Exception):
    """Code of the program ran."""


def asked(*_):
    raise Asked


class SaysAnother:
    __class__ = property(asked)


class AskedClass(type):
    # Not `__subclasscheck__`, which `raise` asks.
    __eq__ = __ne__ = __instancecheck__ = asked
    __hash__ = type.__hash__


class NamedClass(AskedClass):
    __name__ = "Another"


class AskedText(str, metaclass=AskedClass):
    __slots__ = ()
    __class__ = property(asked)
    __str__ = __repr__ = __eq__ = __len__ = __bool__ = __format__ = asked
    __hash__ = str.__hash__


class AskedList(list, metaclass=AskedClass):
    __class__ = property(asked)
    __str__ = __repr__ = __eq__ = __bool__ = asked
    __hash__ = None


class AskedDict(dict, metaclass=AskedClass):
    __class__ = property(asked)
    __str__ = __repr__ = __eq__ = __bool__ = asked
    __hash__ = None


@pytest.mark.parametrize(
    ("statement", "params", "kept", "has_params"),
    [
        # Made in the test: other tests ask every object there is.
        (lambda: unittest.mock.Mock(spec=str), lambda: None, None, False),
        (SaysAnother, lambda: None, None, False),
        (lambda: AskedText(COUNT), lambda: None, COUNT, False),
        (lambda: COUNT, lambda: unittest.mock.Mock(spec=list), COUNT, True),
        (lambda: COUNT, SaysAnother, COUNT, True),
        (lambda: COUNT, lambda: AskedList(), COUNT, True),
        (lambda: COUNT, lambda: AskedDict(), COUNT, True),
        (lambda: "SELECT ?", lambda: AskedList([1]), "SELECT ?", True),
        (lambda: "SELECT :a", lambda: AskedDict(a=1), "SELECT :a", True),
        (lambda: "SELECT ?", lambda: (AskedText("a"),), "SELECT ?", True),
        (lambda: "SELECT ?", lambda: (SaysAnother(),), "SELECT ?", True),
    ],
)
def test_a_record_asks_nothing_of_what_a_call_is_given(statement, params, kept, has_params):
    statement, params = statement(), params()
    env = Environment.loads(IMAGE)
    wanted = outcome_of(env.episode().sql, statement, params)
    episode = env.episode()
    record = episode.record()
    assert outcome_of(episode.sql, statement, params) == wanted
    (event,) = record.events
    assert (event.statement, event.has_params) == (kept, has_params)
    assert (event.ended == "done") == (type(wanted) is list) and record.left_out == 0
    assert_whole(record)


def test_a_record_asks_nothing_of_an_exception():
    # A handler of a signal, for one, can raise what it likes in a call.
    class Error(Exception, metaclass=NamedClass):
        __class__ = property(asked)
        __str__ = __repr__ = asked
        args = property(asked)
        code = property(asked)

    class Code:
        __eq__ = __bool__ = __index__ = asked
        __hash__ = None

    coded = forklite.SqliteError("said")
    coded.code = Code()
    named = type("Named", (Exception,), {})
    named.__name__ = AskedText("Other")
    unknown = SaysAnother()
    cut = unicode_error("utf-8", AskedText("a"), 0, 1, "said")
    sent = [Error(), ValueError(unknown), forklite.LimitError(AskedText("a")), coded, named()]
    sent.append(cut)
    said = [("Error", None), ("ValueError", None), ("LimitError", None), ("SqliteError", "said")]
    episode = Environment.loads(IMAGE, deadline=600.0, quota_pages=600).episode()
    record = episode.record()
    here = episode.checkpoint()
    for error in sent:
        episode._current = Stand(here, error=error)
        try:
            episode.sql(COUNT)
        except BaseException as raised:
            assert raised is error
    assert [(event.error, event.message) for event in record.events] == [
        *said,
        ("Other", None),
        ("UnicodeEncodeError", None),
    ]
    assert all(event.code is None for event in record.events) and record.left_out == 0
    assert_whole(record)


def unicode_error(*args):
    error = UnicodeEncodeError("utf-8", "a", 0, 1, "said")
    error.args = args
    return error


def test_an_exception_whose_text_cannot_be_made_has_its_event():
    episode = Environment.loads(IMAGE).episode()
    record = episode.record()
    here = episode.checkpoint()
    large = 10**5000    # which Python gives no text of
    # Not `None` for sure: a test that raises in a trace, as those of an
    # interrupt do, can leave one that Python takes for handled still.
    handled = sys.exception()
    for error, has_message in (
        (unicode_error("utf-8", "a", 0, 1, "said"), True),
        (unicode_error("x"), False),
        (unicode_error(), False),
        (unicode_error("utf-8", "a", 0, 1, large), False),
        (unicode_error("utf-8", "a", 0, large, "said"), False),
        (unicode_error("utf-8", "a", -large, 1, "said"), False),
        (ValueError("said"), True),
        (ValueError("said", "more"), True),
        (ValueError(), True),
        (ValueError(large), False),
        (ValueError("said", large), False),
    ):
        episode._current = Stand(here, error=error)
        with pytest.raises(type(error)) as raised:
            episode.sql(COUNT)
        assert raised.value is error and error.__context__ is handled
        event = record.events[-1]
        assert (event.ended, event.error) == ("error", type(error).__name__)
        assert event.message == (str(error) if has_message else None)
    assert len(record.events) == 11 and record.left_out == 0
    assert_whole(record)


def test_a_record_asks_nothing_of_the_environment_in_a_call():
    class Own(Environment):
        fails = False

        @property
        def database(self):
            if self.fails:
                raise Asked
            return super().database

    env = Own(forklite.loads(IMAGE))
    episode = env.episode()
    record = episode.record()
    env.fails = True
    assert episode.sql(COUNT) == [(ROWS,)]
    with pytest.raises(forklite.SqliteError):
        episode.sql("SELEC")
    episode.branch()
    episode.reset()
    assert len(record.events) == 4 and record.left_out == 0


def test_what_only_says_that_it_is_a_snapshot_is_none():
    class Says:
        __class__ = forklite.Snapshot

        def is_of(self, _database):
            return True

    for recorded in (False, True):
        episode = Environment.loads(IMAGE).episode()
        here = episode.checkpoint()
        if recorded:
            episode.record()
        with pytest.raises(TypeError, match="not to Says"):
            episode.rewind(Says())
        assert episode.checkpoint() is here


@pytest.mark.parametrize("error", [MemoryError, RecursionError])
@pytest.mark.parametrize("method", ["sql", "fails", "rewind", "reset", "branch"])
def test_a_call_whose_event_cannot_be_kept_does_what_it_does(method, error):
    # Outside of the record, as its arguments are made.
    class NoMark(Stand):
        def _mark(self):
            raise error

    env = Environment.loads(IMAGE)
    episode = env.episode()
    record = episode.record()
    after = episode.checkpoint().execute("DELETE FROM t WHERE id = 1")
    begun = threading.Event()
    go = threading.Event()
    go.set()
    episode._current = NoMark(episode.checkpoint(), begun, go)
    if method == "sql":
        assert episode.sql("DELETE FROM t WHERE id = 1 RETURNING id") == [(1,)]
        assert episode.sql(COUNT) == [(ROWS - 1,)]
    elif method == "fails":
        with pytest.raises(forklite.SqliteError):
            episode.sql("SELEC")
        episode._current = episode._current.snapshot
        episode.sql(COUNT)
    elif method == "rewind":
        episode.rewind(after)
        assert episode.sql(COUNT) == [(ROWS - 1,)]
    elif method == "reset":
        episode.reset()
        assert episode.sql(COUNT) == [(ROWS,)]
    else:
        branch = episode.branch()
        branch._current = after
        assert branch.sql(COUNT) == [(ROWS - 1,)] and branch.record() is record
    # The record ends at the first event it misses.
    assert record.events == () and record.left_out == 2
    assert_whole(record)


def test_a_call_near_the_limit_of_recursion_does_what_it_does_without_a_record():
    env = Environment.loads(IMAGE)
    after = env.base.execute("DELETE FROM t WHERE id = 9")

    def down(depth, method, args):
        if depth:
            return down(depth - 1, method, args)
        return method(*args)

    def ends(depth, method, args, recorded):
        episode = env.episode()
        record = episode.record() if recorded else None
        try:
            made = down(depth, getattr(episode, method), args)
        except RecursionError:
            made = RecursionError
        except forklite.SqliteError:
            made = forklite.SqliteError
        if isinstance(made, Episode):
            made = Episode
        if recorded:
            assert_whole(record)
            told.add((len(record.events), record.left_out))
            # An event for each call that did something, or it is counted.
            if made is not RecursionError:
                assert len(record.events) + record.left_out == 1, depth
        return made, episode.checkpoint().same_as(env.base)

    calls = [
        ("sql", ("DELETE FROM t WHERE id = 1 RETURNING id",)),
        ("sql", ("SELEC",)),
        ("rewind", (after,)),
        ("reset", ()),
        ("branch", ()),
    ]
    limit = sys.getrecursionlimit()
    depth, frame = 0, sys._getframe()
    while frame is not None:
        depth, frame = depth + 1, frame.f_back
    sys.setrecursionlimit(depth + 200)
    try:
        for method, args in calls:
            told = set()
            wanted = [ends(near, method, args, False) for near in range(150, 210)]
            assert [ends(near, method, args, True) for near in range(150, 210)] == wanted
            assert wanted[0][0] is not RecursionError and wanted[-1][0] is RecursionError
            # There was a depth where the call could be made and not the record.
            assert {(1, 0), (0, 1)} <= told, method
    finally:
        sys.setrecursionlimit(limit)


def test_a_traceback_that_is_kept_keeps_no_state_the_episode_has_left():
    env = Environment.loads(IMAGE)

    def live(recorded):
        episode = env.episode()
        if recorded:
            episode.record()
        episode.sql("INSERT INTO t(pad) VALUES (zeroblob(1000000))")
        try:
            episode.sql("SELEC")
        except forklite.SqliteError as error:
            kept = error
        episode.reset()
        gc.collect()
        assert kept.__traceback__ is not None
        return env.database.stats()["live_pages"]

    env.episode().sql(COUNT)
    gc.collect()
    before = env.database.stats()["live_pages"]
    assert live(False) == live(True) == before


# ---------------------------------------------------------------------------
# Threads.


def on_threads(*tasks):
    errors = []

    def work(task):
        try:
            task()
        except BaseException as error:
            errors.append(error)

    threads = [threading.Thread(target=work, args=(task,), daemon=True) for task in tasks]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join(WAIT * 4)
    if errors:
        raise errors[0]
    assert not any(thread.is_alive() for thread in threads)


@pytest.mark.parametrize("most", [10_000, 700, 0])
def test_no_event_of_many_threads_is_lost_or_told_wrong(most):
    env = Environment.loads(IMAGE)
    episode = env.episode()
    record = episode.record(max_events=most)
    barrier = threading.Barrier(8, timeout=WAIT)
    branches = [episode.branch() for _ in range(8)]

    def plays(branch, name):
        def task():
            barrier.wait()
            for number in range(50):
                branch.sql(f"UPDATE t SET v = '{name} {number}' WHERE id = 1")
                before = branch.checkpoint()
                branch.branch().sql(f"SELECT '{name}'")
                branch.reset()
                branch.rewind(before)
                len(record.states)

        return task

    interval = sys.getswitchinterval()
    sys.setswitchinterval(1e-6)
    try:
        on_threads(*(plays(branch, name) for name, branch in enumerate(branches)))
    finally:
        sys.setswitchinterval(interval)
    total = 8 + 8 * 50 * 5
    assert len(record.events) == min(most, total)
    assert record.left_out == total - len(record.events)
    assert_whole(record)
    # Each episode went from state to state by itself, whatever the others did.
    at = {one.number: one.state for one in record.episodes}
    for event in record.events:
        assert event.left == at[event.episode]
        at[event.episode] = event.reached
    if most > total:
        assert len(record.states) == 1 + 8 * 50
        parents = {one.number: one.parent for one in record.states}
        for number in range(2, 10):
            line, state = [], at[number]
            while state is not None:
                line.append(state)
                state = parents[state]
            assert len(line) == 51


def test_what_is_made_of_a_record_is_of_one_moment_while_others_add_to_it():
    episode = Environment.loads(IMAGE).episode()
    record = episode.record(max_events=600)
    done = threading.Event()

    def adds(branch):
        try:
            for _ in range(200):
                branch.sql("UPDATE t SET v = v + 1 WHERE id = 1")
                branch.branch().sql(COUNT)
                branch.reset()
        finally:
            done.set()

    def reads():
        seen = 0
        while not done.is_set():
            data = record.to_dict()
            events, left_out = len(data["events"]), data["left_out"]
            assert (events == 600 or not left_out) and events + left_out >= seen
            seen = events + left_out
            numbers = {one["number"] for one in data["states"]}
            episodes = {one["number"] for one in data["episodes"]}
            for event in data["events"]:
                assert {event["left"], event["reached"]} <= numbers
                assert event["episode"] in episodes
            drawings(record)

    one, other = episode.branch(), episode.branch()
    on_threads(lambda: adds(one), lambda: adds(other), reads)
    assert_whole(record)
    assert_drawn(record)


class Stand:
    """In the place of the snapshot an episode is at: it waits for an event
    before it gives a connection, or has none to give."""

    def __init__(self, snapshot, begun=None, go=None, error=None):
        self.snapshot, self.begun, self.go, self.error = snapshot, begun, go, error

    def begin(self):
        if self.error is not None:
            raise self.error
        self.begun.set()
        assert self.go.wait(WAIT)
        return self.snapshot.begin()

    def _mark(self):
        return self.snapshot._mark()


def test_a_statement_that_runs_holds_up_no_other_episode_of_the_record():
    episode = Environment.loads(IMAGE).episode()
    record = episode.record()
    branch = episode.branch()
    begun, go = threading.Event(), threading.Event()
    episode._current = Stand(episode.checkpoint(), begun, go)

    def other():
        try:
            assert begun.wait(WAIT)
            branch.sql(COUNT)
            branch.branch()
            assert len(record.events) == 3
        finally:
            go.set()

    on_threads(lambda: episode.sql("DELETE FROM t WHERE id = 1"), other)
    assert moves(record) == [("branch", 1, 1, 1), ("sql", 2, 1, 1), ("branch", 2, 1, 1)] + [
        ("sql", 1, 1, 2)
    ]


# ---------------------------------------------------------------------------
# An interrupt at every step.

TRACED = {
    function.__code__
    for function in vars(Episode).values()
    if hasattr(function, "__code__")
} | {
    function.__code__
    for holder in (_record, *(each for each in vars(_record).values() if isinstance(each, type)))
    for function in vars(holder).values()
    if hasattr(function, "__code__") and function.__code__.co_filename == _record.__file__
}


class Interrupted:
    """One call with an interrupt at the `place`-th of the steps where Python
    can raise one, in the methods of an episode and in all of the record. As
    in test_env.py, where the steps are named."""

    STEPS = ("CALL", "RESUME", "JUMP_BACKWARD", "POP_JUMP_B", "BEFORE_WITH", "WITH_EXCEPT_START")

    def __init__(self, place):
        self.left, self.takes = place, {}

    def trace(self, frame, event, _arg):
        if frame.f_code not in TRACED:
            return None
        frame.f_trace_opcodes = True
        if event == "opcode":
            if self.takes.get(frame):
                self.left -= 1
                if self.left == 0:
                    raise KeyboardInterrupt
            step = dis.opname[frame.f_code.co_code[frame.f_lasti]]
            self.takes[frame] = step.startswith(self.STEPS)
        return self.trace

    def call(self, function, *args):
        """What the call returned and what it raised, one of them `None`."""
        before = sys.gettrace()
        sys.settrace(self.trace)
        try:
            return function(*args), None
        except BaseException as error:
            return None, error.with_traceback(None)
        finally:
            sys.settrace(before)
            self.takes.clear()


WRITE = "UPDATE t SET v = v + 1 RETURNING v"


@pytest.mark.parametrize("most", [10_000, 2])
@pytest.mark.parametrize(
    ("method", "argument"),
    [
        ("sql", WRITE),
        ("sql", COUNT),
        ("sql", "SELEC"),
        ("sql", "DROP TABLE t"),
        ("rewind", "known"),
        ("rewind", "not known"),
        ("reset", None),
        ("branch", None),
    ],
)
def test_an_interrupt_at_any_step_leaves_the_episode_and_the_record_right(method, argument, most):
    env = Environment.loads(IMAGE)
    unknown = env.base.execute("DELETE FROM t WHERE id = 9")

    def begun():
        """An episode with a record, three events, and a version it left."""
        episode = env.episode()
        record = episode.record(max_events=most)
        episode.sql("UPDATE t SET v = 7")
        known = episode.checkpoint()
        episode.sql(COUNT)
        # The last, so that the record has a state it has not looked up yet.
        episode.sql("UPDATE t SET v = 8")
        args = {None: (), "known": (known,), "not known": (unknown,)}.get(argument, (argument,))
        return episode, record, args

    episode, record, args = begun()
    # Once with no interrupt: Python 3.12 can trace no step the first time.
    _, wanted = Interrupted(0).call(getattr(episode, method), *args)
    place, with_the_event = 0, set()
    while True:
        place += 1
        episode, record, args = begun()
        here, had = episode.checkpoint(), len(record.events) + record.left_out
        call = Interrupted(place)
        made, error = call.call(getattr(episode, method), *args)
        now = len(record.events) + record.left_out
        assert_whole(record)
        if call.left > 0:
            break
        assert type(error) is KeyboardInterrupt, place
        # The episode is where it was, and the event is there whole or is not.
        assert episode.checkpoint().same_as(here), place
        assert now - had in (0, 1), place
        with_the_event.add(now - had)
        # Nothing is left taken: another thread can go on, and the next event
        # says where the episode is, whatever the last one came to.
        branch = []
        on_threads(lambda: branch.append(episode.branch()), lambda: len(record.states))
        branch[0].sql(COUNT)
        assert len(record.events) + record.left_out == now + 2
        assert_whole(record)
        if most > 100:
            assert record.events[-2].left == 3 and record.events[-1].left == 3
    assert with_the_event == {0, 1} and place > 5
    # And with no interrupt the call is as any other.
    assert type(error) is type(wanted) and now == had + 1
    assert (made is not None) == (method == "branch" or argument in (WRITE, COUNT))
    moved = argument in (WRITE, "known", "not known") or method == "reset"
    assert episode.checkpoint().same_as(here) == (not moved)


class Between(Interrupted):
    """One call with an event of another episode at the `place`-th step."""

    def __init__(self, place, does):
        super().__init__(place)
        self.does = does

    def trace(self, frame, event, arg):
        try:
            return super().trace(frame, event, arg)
        except KeyboardInterrupt:
            # Python traces nothing that is called from here.
            self.does()
            return self.trace


@pytest.mark.parametrize("room", [0, 1, 2, 10_000])
def test_an_event_of_another_episode_can_come_at_any_step(room):
    # What the threads above do by chance, at each step and with room for few.
    env = Environment.loads(IMAGE)
    Interrupted(0).call(env.episode().sql, COUNT)
    place, orders = 0, set()
    while True:
        place += 1
        episode = env.episode()
        record = episode.record(max_events=1 + room)
        other = episode.branch()
        call = Between(place, lambda other=other: other.sql("DELETE FROM t WHERE id = 1"))
        assert call.call(episode.sql, "DELETE FROM t WHERE id = 2") == ([], None)
        if call.left > 0:
            break
        found = moves(record)[1:]
        assert len(found) == min(room, 2) and record.left_out == 2 - len(found), place
        assert_whole(record)
        orders.add(tuple(event[1] for event in found))
        if room >= 2:
            # Each made a state of its own from the first.
            assert [(event[2], event[3]) for event in found] == [(1, 2), (1, 3)]
    wanted = {0: {()}, 1: {(1,), (2,)}}.get(room, {(1, 2), (2, 1)})
    assert orders == wanted


def test_the_dictionary_is_of_one_moment_whatever_step_an_event_comes_at():
    # The one order that is not plain: an event is counted as left out, for
    # want of memory, while a thread that had looked before that adds its own.
    env = Environment.loads(IMAGE)
    Interrupted(0).call(env.episode().record().to_dict)
    place, found = 0, set()
    while True:
        place += 1
        episode = env.episode()
        record = episode.record()
        episode.sql(COUNT)
        record._left_out.add()
        moments = [(1, 1)]

        def does(record=record, moments=moments):
            record._left_out.add()
            moments.append((1, 2))
            record._log.setdefault(2, record._log[1])
            moments.append((2, 2))

        call = Between(place, does)
        data, error = call.call(record.to_dict)
        assert error is None
        if call.left > 0:
            break
        found.add((len(data["events"]), data["left_out"]))
        assert found <= set(moments), place
    assert found == {(1, 1), (2, 2)}


class SentError(Interrupted):
    """One call with a `MemoryError` that a program sent at the `place`-th step."""

    def trace(self, frame, event, arg):
        try:
            return super().trace(frame, event, arg)
        except KeyboardInterrupt:
            raise MemoryError("sent") from None


def test_a_memory_error_that_was_sent_is_raised_or_ends_the_record():
    env = Environment.loads(IMAGE)
    Interrupted(0).call(env.episode().sql, WRITE)
    place, found = 0, set()
    while True:
        place += 1
        episode = env.episode()
        record = episode.record()
        call = SentError(place)
        made, error = call.call(episode.sql, WRITE)
        if call.left > 0:
            break
        assert_whole(record)
        moved = not episode.checkpoint().same_as(env.base)
        found.add((error is not None, moved, len(record.events), record.left_out))
        assert error is None or (type(error) is MemoryError and made is None)
        assert error is not None or made == [(1,)] * ROWS
    raised = {each[1:] for each in found if each[0]}
    swallowed = {each[1:] for each in found if not each[0]}
    # Raised, and the episode is where it was; or the call did what it does and
    # the record has ended, with the event or without.
    assert raised and all(not moved for moved, _, _ in raised)
    assert swallowed == {(True, 0, 1), (True, 1, 1)}


def test_an_exception_that_is_sent_to_a_thread_stops_no_other_episode():
    # What the test above does step by step, by the means programs use.
    import ctypes

    class Sent(BaseException):
        pass

    send = ctypes.pythonapi.PyThreadState_SetAsyncExc
    episode = Environment.loads(IMAGE).episode()
    record = episode.record(max_events=100_000)
    one, other = episode.branch(), episode.branch()
    ready, done = queue.SimpleQueue(), threading.Event()

    def works():
        caught, told = 0, None
        while not done.is_set():
            try:
                while not done.is_set():
                    # In here, where the next one is caught wherever it comes.
                    if told != caught:
                        ready.put(caught)
                        told = caught
                    one.sql("UPDATE t SET v = v + 1 WHERE id = 1")
                    one.reset()
            except Sent:
                caught += 1

    thread = threading.Thread(target=works, daemon=True)
    with without_the_collector():
        thread.start()
        try:
            for number in range(200):
                assert ready.get(timeout=WAIT) == number
                other.sql(COUNT)
                send(ctypes.c_ulong(thread.ident), ctypes.py_object(Sent))
            assert ready.get(timeout=WAIT) == 200
        finally:
            done.set()
        thread.join(WAIT)
    assert not thread.is_alive()
    assert [event.episode for event in record.events].count(3) == 200
    assert_whole(record)
