"""Copies of databases that are worked on by number: what the tools do."""

import contextlib
import re
import secrets
import sqlite3
import threading
import time
from collections import OrderedDict
from dataclasses import dataclass

import forklite
from forklite.env import Environment

from . import files, values
from .errors import Refused

POLICIES = {
    "read_only": "only read rows",
    "dml": "read rows, and insert, update and delete them",
    "dml_ddl": "read and change rows, and create, alter and drop tables",
}

# What one answer holds at most. A model reads all of it.
ROWS_SHOWN = 50
ROWS_SHOWN_OF_A_TABLE = 10
BYTES_SHOWN = 32_768
TABLES_SHOWN = 100
COLUMNS_SHOWN = 200
NAME_SHOWN = 100
ERROR_SHOWN = 1_000
# The names and types of the tables, which a model needs whole to use them.
BYTES_DESCRIBED = 131_072

NOT_COMPARED = {
    "virtual": "a virtual table, whose rows are not compared",
    "replaced": "its CREATE TABLE statement changed",
    "removed": "the table was dropped",
    "no_key": "its columns hide the rowid, so rows cannot be told apart",
    "refused": "SQLite cannot compare it, as when it has too many columns",
}


@dataclass(frozen=True)
class Settings:
    """What the person who starts the server allows. No tool changes it."""

    policy: str = "dml"
    # SQLite is not stopped in the middle of one call of a function.
    seconds: float = 30.0
    # Of 4 KiB: what one statement may write, and what a whole workspace may
    # hold besides the database as it was opened.
    statement_pages: int = 16_384
    workspace_pages: int = 65_536
    max_file_bytes: int = 256_000_000
    max_workspaces: int = 4
    kept_states: int = 20
    # How long to wait for a database that another program has locked.
    lock_seconds: float = 5.0

    def __post_init__(self):
        if self.policy not in POLICIES:
            raise ValueError(f"the policy is one of {', '.join(POLICIES)}")
        for name in (
            "seconds",
            "statement_pages",
            "workspace_pages",
            "max_file_bytes",
            "max_workspaces",
            "kept_states",
        ):
            if not getattr(self, name) > 0:
                raise ValueError(f"{name} is more than 0")
        if not self.lock_seconds >= 0:
            raise ValueError("lock_seconds is not less than 0")

    def described(self):
        return {
            "sql_may": POLICIES[self.policy],
            "seconds_of_a_statement": self.seconds,
            "bytes_a_statement_may_write": self.statement_pages * 4096,
            "bytes_the_changes_may_hold": self.workspace_pages * 4096,
            "states_kept": self.kept_states,
        }


class Workspaces:
    """The workspaces of a server. Any thread may call it."""

    def __init__(self, folders, settings=None):
        self.folders = files.Folders(folders)
        self.settings = settings or Settings()
        self._lock = threading.Lock()
        self._open = {}
        self._opening = 0

    def open(self, path):
        path = self.folders.existing(path)
        with self._lock:
            if len(self._open) + self._opening >= self.settings.max_workspaces:
                raise Refused(
                    f"{self.settings.max_workspaces} workspaces are open, which is the limit; "
                    f"close one first: {', '.join(self._open) or 'they are still being opened'}"
                )
            self._opening += 1
        workspace = None
        try:
            made = Workspace(path, self.settings)
            described = made.describe()
            workspace = made
        finally:
            with self._lock:
                self._opening -= 1
                if workspace is not None:
                    name = secrets.token_hex(4)
                    self._open[name] = workspace
        return {"workspace": name, "state": 0, **described, "limits": self.settings.described()}

    def run(self, workspace, statement, params=None):
        return self._find(workspace).run(statement, params)

    def changes(self, workspace):
        return self._find(workspace).changes()

    def go_back(self, workspace, state=0):
        return self._find(workspace).go_back(state)

    def export(self, workspace, path):
        # The name is looked at before the work, and once more by the system
        # when the file is made.
        path = self.folders.new(path)
        image = self._find(workspace).image()
        files.write_new(path, image)
        return {"path": str(path), "bytes": len(image)}

    def close(self, workspace):
        with self._lock:
            found = self._open.pop(workspace, None)
        if found is None:
            raise self._unknown(workspace)
        found.close()

    def _find(self, workspace):
        with self._lock:
            found = self._open.get(workspace)
        if found is None:
            raise self._unknown(workspace)
        return found

    def _unknown(self, workspace):
        with self._lock:
            names = ", ".join(self._open)
        return Refused(
            f"no workspace {workspace!r} is open; "
            + (f"these are: {names}" if names else "open a database first")
        )


class Workspace:
    """One copy of a database, the state it is at and the states before.

    A state is a number and never changes. 0 is the database as it was opened;
    each statement that changes something makes the next one.
    """

    def __init__(self, path, settings):
        self._settings = settings
        image = files.copy_database(
            path, max_bytes=settings.max_file_bytes, wait=settings.lock_seconds
        )
        try:
            environment = Environment.loads(
                image,
                policy=settings.policy,
                deadline=settings.seconds,
                quota_pages=settings.statement_pages,
            )
        except forklite.Error as error:
            raise Refused(f"{path.name} could not be opened: {error}") from error
        self._base = environment.base
        self._database = environment.database
        self._episode = environment.episode()
        self._states = OrderedDict()
        # How many pages a kept state does not share with another, by the
        # numbers of the two.
        self._apart = {}
        self._state = 0
        self._last = 0
        # An episode is for one thread at a time: of two statements at once
        # one would be lost.
        self._lock = threading.Lock()
        self._closed = False

    @contextlib.contextmanager
    def _held(self):
        with self._lock:
            if self._closed:
                raise Refused("the workspace was closed")
            yield

    def close(self):
        # Without waiting for a statement that runs: it ends by itself, and
        # the calls that wait for it find the workspace closed.
        self._closed = True

    def describe(self):
        """The tables and views, with their columns and how many rows each has."""
        with self._held():
            give_up = time.monotonic() + self._settings.seconds
            # Shadow tables are the inside of a virtual table.
            try:
                listed = self._base.query(
                    "SELECT name, type FROM pragma_table_list WHERE schema = 'main' "
                    "AND type <> 'shadow' AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' "
                    "ORDER BY name"
                )
            except (forklite.Error, ValueError) as error:
                raise Refused(f"its tables could not be read: {self._explain(error)}") from error
            tables, room = [], BYTES_DESCRIBED
            for name, kind in listed[:TABLES_SHOWN]:
                room -= len(name)
                if room <= 0:
                    break
                described, room = self._describe_table(name, kind, give_up, room)
                tables.append(described)
            return {"tables": tables, "tables_left_out": len(listed) - len(tables)}

    def _describe_table(self, name, kind, give_up, room):
        """The table, and what is left of `room` after it."""
        described = {"name": name, "type": kind}
        try:
            columns = self._base.query(
                "SELECT name, type, pk FROM pragma_table_xinfo(?) WHERE hidden <> 1", (name,)
            )
        except (forklite.Error, ValueError) as error:
            return described | {"error": self._explain(error)}, room
        described["columns"] = []
        for column, declared, key in columns[:COLUMNS_SHOWN]:
            # What JSON puts around the two is about thirty characters.
            room -= len(column) + len(declared) + 30
            if room <= 0:
                break
            described["columns"].append(
                {"name": column, "type": declared} | ({"primary_key": True} if key else {})
            )
        if len(columns) > len(described["columns"]):
            described["columns_left_out"] = len(columns) - len(described["columns"])
        # The rows of a view can cost anything to count.
        if kind != "view":
            described["rows"] = None
            if time.monotonic() < give_up:
                quoted = name.replace('"', '""')
                try:
                    ((described["rows"],),) = self._base.query(f'SELECT count(*) FROM "{quoted}"')
                except forklite.Error as error:
                    described["error"] = self._explain(error)
        return described, room

    def run(self, statement, params=None):
        params = values.parameters(params)
        with self._held():
            before = self._episode.checkpoint()
            try:
                preview = self._episode.sql_preview(
                    statement, params, max_rows=ROWS_SHOWN, max_bytes=BYTES_SHOWN
                )
            except (forklite.Error, ValueError, TypeError, OverflowError) as error:
                raise Refused(self._explain(error)) from error
            if not self._episode.checkpoint().same_as(before):
                pages = self._episode.stats()["pages_changed"]
                if pages > self._settings.workspace_pages:
                    self._episode.rewind(before)
                    raise Refused(
                        "the statement was undone: with it the changes of this workspace would "
                        f"hold more than {self._settings.workspace_pages * 4096} bytes, which the "
                        "person who started the server sets; go back to an earlier state, or "
                        "export what there is and open that"
                    )
                self._keep_state()
            return {
                "columns": [_short(name) for name in preview.columns],
                "rows": [values.row_to_json(row) for row in preview.rows],
                "all_rows": preview.finished,
                "state": self._state,
            }

    def _keep_state(self):
        """Numbers the state the episode is at. The oldest are forgotten when
        there are too many, or when they hold too many pages together."""
        self._last += 1
        self._state = self._last
        now = self._episode.checkpoint()
        for number, snapshot in [(0, self._base), *self._states.items()]:
            self._apart[self._state, number] = self._pages_apart(now, snapshot)
        self._states[self._state] = now
        while len(self._states) > 1 and (
            len(self._states) > self._settings.kept_states
            or self._pages_held() > self._settings.workspace_pages
        ):
            forgotten, _ = self._states.popitem(last=False)
            self._apart = {
                pair: pages for pair, pages in self._apart.items() if forgotten not in pair
            }

    def _pages_apart(self, snapshot, other):
        """How many pages of `snapshot` are not shared with `other`."""
        episode = Environment(self._database, other).episode()
        episode.rewind(snapshot)
        return episode.stats()["pages_changed"]

    def _pages_held(self):
        """How many pages the kept states hold besides those of the start, or a
        few more. Each state is counted by what it does not share with the
        one before it that is nearest to it. `Database.stats` would not do:
        its pages are those of every database of the process."""
        nearest = {}
        for (state, _), pages in self._apart.items():
            nearest[state] = min(pages, nearest.get(state, pages))
        return sum(nearest.values())

    def go_back(self, state=0):
        with self._held():
            if state == 0:
                snapshot = self._base
            elif state in self._states:
                snapshot = self._states[state]
            else:
                kept = ", ".join(str(number) for number in self._states)
                raise Refused(
                    f"state {state} is not kept; 0, the database as it was opened, always is"
                    + (f", and so are {kept}" if kept else "")
                )
            self._episode.rewind(snapshot)
            self._state = state
            return {"state": state}

    def changes(self):
        """What differs between the database as it was opened and the state the
        workspace is at."""
        with self._held():
            now = self._episode.checkpoint()
            try:
                counts = self._base.diff_summary(now)
                shown = self._base.diff_preview(
                    now,
                    max_rows=ROWS_SHOWN,
                    max_rows_per_table=ROWS_SHOWN_OF_A_TABLE,
                    max_bytes=BYTES_SHOWN,
                )
            except (forklite.Error, ValueError) as error:
                raise Refused(self._explain(error)) from error
            state = self._state
        previews = {table.name: table for table in shown.tables}
        tables, not_compared = [], []
        for table in counts.tables:
            if table.not_compared == "shadow":
                continue
            if table.not_compared is not None:
                why = NOT_COMPARED.get(table.not_compared, "it could not be compared")
                not_compared.append({"name": _short(table.name), "why": why})
            elif table.inserted or table.updated or table.deleted:
                tables.append(_changed(table, previews[table.name]))
        return {
            "state": state,
            "tables": tables[:TABLES_SHOWN],
            "tables_left_out": max(0, len(tables) - TABLES_SHOWN),
            "not_compared": not_compared[:TABLES_SHOWN],
            "not_compared_left_out": max(0, len(not_compared) - TABLES_SHOWN),
            "schema": {
                "added": _schema(shown.schema_added, counts.schema_added),
                "removed": _schema(shown.schema_removed, counts.schema_removed),
            },
        }

    def image(self):
        """The database at the state it is at, as the bytes of a file."""
        with self._held():
            return self._episode.checkpoint().to_bytes()

    def _explain(self, error):
        """What an error of forklite means to who wrote the statement. The words
        of SQLite mislead for each of the limits."""
        settings = self._settings
        said = str(error)
        code = getattr(error, "code", None)
        if code == sqlite3.SQLITE_INTERRUPT:
            return f"stopped: it took longer than {settings.seconds:g} s; nothing was changed"
        if code == sqlite3.SQLITE_FULL:
            return (
                f"stopped: it wrote more than {settings.statement_pages * 4096} bytes, the limit "
                "of one statement; nothing was changed; do it in parts"
            )
        if code == sqlite3.SQLITE_AUTH or said.startswith("not authorized"):
            function = re.match(r"not authorized to use function: (\w+)", said)
            what = f"the function {function[1]} is not allowed" if function else "not allowed"
            return (
                f"{what}: here SQL may {POLICIES[settings.policy]}, one statement at a time and "
                "with no BEGIN, COMMIT, SAVEPOINT, ATTACH or VACUUM; the person who started the "
                "server sets this; nothing was changed"
            )
        if said.startswith("cannot VACUUM"):
            return "VACUUM is not allowed here; nothing was changed"
        if said == "Multiple statements provided":
            return "give one statement in each call; nothing was run"
        return said if len(said) <= ERROR_SHOWN else said[:ERROR_SHOWN] + "..."


def _short(name):
    """A name in an answer, which may be any text."""
    return name if len(name) <= NAME_SHOWN else name[:NAME_SHOWN] + "..."


def _changed(table, shown):
    return {
        "name": _short(table.name),
        "inserted": table.inserted,
        "updated": table.updated,
        "deleted": table.deleted,
        "key": [_short(name) for name in shown.key],
        "columns": [_short(name) for name in shown.columns],
        "all_rows": shown.finished,
        "first_inserted": [_row(*row) for row in shown.inserted],
        "first_updated": [_row(*row) for row in shown.updated],
        "first_deleted_keys": [values.row_to_json(key) for key in shown.deleted],
    }


def _row(key, row):
    return {"key": values.row_to_json(key), "values": values.row_to_json(row)}


def _schema(rows, count):
    return {
        "count": count,
        "first": [
            {"type": kind, "name": name, "table": table, "sql": sql}
            for kind, name, table, sql in (values.row_to_json(row) for row in rows)
        ],
    }
