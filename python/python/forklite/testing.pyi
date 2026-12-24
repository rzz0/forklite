from collections.abc import Iterable, Mapping
from typing import Literal

from . import Diff, Error, Snapshot

# No `bool`: one is a TypeError here, also where a type checker takes it.
Value = None | int | float | str | bytes
Values = Mapping[str, Value]
Kind = Literal["table", "index", "view", "trigger"]

class NotEvaluatedError(Error): ...

class Changes:
    def __init__(
        self,
        before: Snapshot,
        after: Snapshot,
        *,
        accept: Iterable[str] = (),
        count_sqlite: bool = False,
    ) -> None: ...
    @property
    def diff(self) -> Diff: ...
    def inserted(self, table: str, where: Values, *, now: Values | None = None) -> None: ...
    def updated(
        self,
        table: str,
        where: Values,
        *,
        was: Values | None = None,
        now: Values | None = None,
        also: Iterable[str] = (),
    ) -> None: ...
    def deleted(self, table: str, where: Values, *, was: Values | None = None) -> None: ...
    def schema_added(self, kind: Kind, name: str) -> None: ...
    def schema_removed(self, kind: Kind, name: str) -> None: ...
    def no_other(self) -> tuple[str, ...]: ...
