"""The dictionary of a record as a drawing, in the text Mermaid or Graphviz
reads.

It is made of what `Record.to_dict` returns and of nothing else.

A label can hold text that nobody has read: a statement, a message, the name of
a class. In both formats one rule keeps it in its label. Of any text only the
letters and digits of ASCII and the space are written as they are, and every
other character is written by its number, or as the escape Python has for it
where the format has no use for the number. What means something to a parser, to
the Markdown and the icons Mermaid looks for in a label, or to HTML, has a
character that is none of those, but for two words Mermaid finds in a label
too, which are not written as they are either. So the drawing is ASCII, and no
encoding of a file or a terminal can change it.
"""

import re

_WORD = re.compile(r"\S+")
_NOT_PLAIN = re.compile("[^A-Za-z0-9 ]")
# Mermaid reads these two wherever they are, in quotes as well. A line that has
# `direction LR`, or another of its directions, is that to it and nothing else.
# A text that has `C4Container`, or three more names that begin so, is a
# diagram of another kind. They are looked for before the numbers are read, so
# it is enough that the first letter is one.
_NOT_PLAIN_IN_MERMAID = re.compile("[^A-Za-z0-9 ]|d(?=irection)|C(?=4)")


def _line(text, most):
    """`text` on one line, with one space for each run of white space, and no
    more than `most` characters of it. What was cut ends in an ellipsis."""
    line = ""
    for word in _WORD.finditer(text):
        begin, end = word.span()
        # No more than is needed: a text can be of any length.
        line += (" " if line else "") + text[begin : min(end, begin + most + 1)]
        if len(line) > most:
            return _visible(line[:most].rstrip()) + "\u2026"
    return _visible(line)


def _visible(line):
    # A control character is not allowed in SVG, a lone surrogate in no file,
    # and one that turns the direction of writing would show another text.
    return "".join(char if char.isprintable() else _escaped(char) for char in line)


def _escaped(char):
    return char.encode("unicode_escape").decode("ascii")


def _said(place, event):
    """What is said of an event in words of this module and numbers."""
    what = event["kind"]
    if what == "branch":
        what = f"branch makes episode {event['branch']}"
    elif what == "sql":
        given = " with parameters" if event["has_params"] else ""
        cut = ", rows cut" if event["finished"] is False else ""
        what = f"sql{given} {event['ended']}{cut}"
    return [f"event {place}", f"episode {event['episode']}", what]


def _texts(event, most):
    """The lines that hold text of the program: the statement and the error."""
    if event["kind"] != "sql":
        return []
    statement = event["statement"]
    lines = ["no text" if statement is None else _line(statement, most)]
    if event["error"] is not None:
        told = [_line(event["error"], most)]
        if event["code"] is not None:
            told.append(str(event["code"]))
        if event["message"] is not None:
            told.append(_line(event["message"], most))
        lines.append(" ".join(told))
    # An empty statement is no line.
    return [line for line in lines if line]


def _parts(data, most):
    """What there is to draw: each state, by its number, with its label; each
    event, by its place, with the two parts of its label and whether it
    failed; and what is said of the events that are not there."""
    origins = {"start": ["start"], "elsewhere": ["from elsewhere"]}
    states = [
        (state["number"], [f"state {state['number']}", *origins.get(state["origin"], [])])
        for state in data["states"]
    ]
    events = [
        (
            place,
            event,
            _said(place, event),
            _texts(event, most),
            event["ended"] not in (None, "done"),
        )
        for place, event in enumerate(data["events"], 1)
    ]
    count = data["left_out"]
    left_out = "1 event left out" if count == 1 else f"{count} events left out"
    return states, events, [left_out] if count else None


def _mermaid_number(found):
    char = found[0]
    # Mermaid has marks of its own in the place of `#` and `;` while it works,
    # and looks for them in what it has drawn. They begin with these two.
    if char in "\ufb02\xb6":
        return "".join(f"#{ord(one)};" if one == "\\" else one for one in _escaped(char))
    return f"#{ord(char)};"


def _in_mermaid(lines):
    # `#60;` is a character by its number, in base 10. There is no `:` in a
    # line that has one: Mermaid takes the `;` off the last number of a line
    # with `style`, and then a `:`, before it.
    plain = (_NOT_PLAIN_IN_MERMAID.sub(_mermaid_number, line) for line in lines)
    return f'"{"<br/>".join(plain)}"'


def mermaid(data, most):
    states, events, left_out = _parts(data, most)
    drawn = ["flowchart TD"]
    drawn += [f"    s{number}([{_in_mermaid(label)}])" for number, label in states]
    # Text of the program is on a line between two nodes and never in a node.
    # Of a node Mermaid makes the numbers characters again first, and then
    # looks for icons, formulas and Markdown in what they give.
    for place, event, said, texts, failed in events:
        left, reached = event["left"], event["reached"]
        if left != reached:
            arrow = "-->" if event["kind"] == "sql" else "-.->"
            drawn.append(f"    s{left} {arrow}|{_in_mermaid(said + texts)}| s{reached}")
            continue
        # Not an arrow from the state to itself: Mermaid 11 gives the parts of
        # every such arrow of one node the same names, and the last one wins.
        marked = ":::failed" if failed else ""
        drawn.append(f"    e{place}[{_in_mermaid(said)}]{marked}")
        beside = f"|{_in_mermaid(texts)}|" if texts else ""
        drawn.append(f"    s{left} -.-{beside} e{place}")
    if left_out:
        drawn.append(f"    out[{_in_mermaid(left_out)}]")
    drawn.append("    classDef failed stroke:#c00,stroke-width:3px")
    return "\n".join(drawn) + "\n"


def _dot_number(found):
    char = found[0]
    # Graphviz makes bytes that are not UTF-8 of the numbers of these.
    if char > "\uffff" or char == "\u07ff":
        char = _escaped(char)
    # It puts the character in the place of `&#60;` first, and looks for what
    # follows a backslash after that. So a backslash is written as two.
    return "\\" + char if char[0] == "\\" else f"&#{ord(char)};"


def _in_dot(lines):
    return '"' + r"\n".join(_NOT_PLAIN.sub(_dot_number, line) for line in lines) + '"'


def dot(data, most):
    states, events, left_out = _parts(data, most)
    drawn = ["digraph record {"]
    drawn += [f"    s{number} [label={_in_dot(label)}];" for number, label in states]
    for place, event, said, texts, failed in events:
        left, reached = event["left"], event["reached"]
        label = said + texts
        if left != reached:
            style = "solid" if event["kind"] == "sql" else "dashed"
            drawn.append(f"    s{left} -> s{reached} [style={style}, label={_in_dot(label)}];")
            continue
        color = "red" if failed else "black"
        drawn.append(f"    e{place} [shape=box, color={color}, label={_in_dot(label)}];")
        drawn.append(f"    s{left} -> e{place} [style=dotted, dir=none];")
    if left_out:
        drawn.append(f"    out [shape=box, label={_in_dot(left_out)}];")
    drawn.append("}")
    return "\n".join(drawn) + "\n"
