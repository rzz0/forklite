import sqlite3
from typing import Literal, TypeVar, overload

from . import Snapshot

C = TypeVar("C", bound=sqlite3.Connection)
IsolationLevel = Literal["", "DEFERRED", "IMMEDIATE", "EXCLUSIVE"] | None

class StdlibFork:
    def __init__(self, snapshot: Snapshot) -> None: ...
    @overload
    def connect(
        self,
        *,
        timeout: float = 5.0,
        detect_types: int = 0,
        isolation_level: IsolationLevel = "",
        check_same_thread: bool = True,
        factory: type[C],
        cached_statements: int = 128,
        autocommit: bool | Literal[-1] = -1,
    ) -> C: ...
    @overload
    def connect(
        self,
        *,
        timeout: float = 5.0,
        detect_types: int = 0,
        isolation_level: IsolationLevel = "",
        check_same_thread: bool = True,
        factory: type[sqlite3.Connection] = ...,
        cached_statements: int = 128,
        autocommit: bool | Literal[-1] = -1,
    ) -> sqlite3.Connection: ...
    def snapshot(self) -> Snapshot: ...
