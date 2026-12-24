from collections.abc import Callable, Iterable
from os import PathLike
from threading import Event
from typing import Any, Generic, Literal, Self, TypedDict, TypeVar

from . import Database, Diff, Params, QueryPreview, Snapshot, Value

T = TypeVar("T")
Item = TypeVar("Item")
# The policies an environment takes: every one but "trusted".
Policy = Literal["read_only", "dml", "dml_ddl"]

class Stats(TypedDict):
    statements: int
    refused: int
    sql_seconds: float
    pages_changed: int

class Environment:
    def __init__(self, database: Database, base: Snapshot | None = None) -> None: ...
    @classmethod
    def load(
        cls,
        path: str | PathLike[str],
        *,
        pool_size: int = 16,
        cache_pages: int = 256,
        lookaside: bool = True,
        policy: Policy = "dml",
        max_rows: int | None = 1_000_000,
        max_bytes: int | None = 67_108_864,
        deadline: float | None = 30.0,
        quota_pages: int | None = 16_384,
    ) -> Self: ...
    @classmethod
    def loads(
        cls,
        data: bytes,
        *,
        pool_size: int = 16,
        cache_pages: int = 256,
        lookaside: bool = True,
        policy: Policy = "dml",
        max_rows: int | None = 1_000_000,
        max_bytes: int | None = 67_108_864,
        deadline: float | None = 30.0,
        quota_pages: int | None = 16_384,
    ) -> Self: ...
    @classmethod
    def restore(
        cls,
        state: str | PathLike[str],
        base: str | PathLike[str],
        *,
        pool_size: int = 16,
        cache_pages: int = 256,
        lookaside: bool = True,
        policy: Policy = "dml",
        max_rows: int | None = 1_000_000,
        max_bytes: int | None = 67_108_864,
        deadline: float | None = 30.0,
        quota_pages: int | None = 16_384,
    ) -> Episode: ...
    @property
    def database(self) -> Database: ...
    @property
    def base(self) -> Snapshot: ...
    def episode(self) -> Episode: ...
    def run(
        self, task: Callable[[Episode], T], episodes: int, workers: int | None = None
    ) -> list[T]: ...
    def map(
        self,
        task: Callable[[Episode, Item], T],
        items: Iterable[Item],
        workers: int | None = None,
        *,
        on_outcome: Callable[[Outcome[T], Item, int, Episode], object] | None = None,
        cancel: Event | None = None,
        keep_exceptions: bool = False,
        keep: Keep | None = None,
    ) -> list[Outcome[T]]: ...

class Keep:
    def __init__(
        self,
        directory: str | PathLike[str],
        when: Callable[[Outcome], object] | None = None,
        max_files: int = 20,
        max_bytes: int = 268_435_456,
    ) -> None: ...
    @property
    def written(self) -> tuple[str, ...]: ...
    @property
    def bytes_written(self) -> int: ...
    @property
    def left_out(self) -> int: ...

# Made by `Environment.map` and not by a program, so no `__init__` is here.
class Outcome(Generic[T]):
    @property
    def ok(self) -> bool: ...
    @property
    def value(self) -> T: ...
    @property
    def error_type(self) -> type[Exception] | None: ...
    @property
    def error_message(self) -> str | None: ...
    @property
    def error_text(self) -> str | None: ...
    @property
    def kept(self) -> str | None: ...
    @property
    def keep_error(self) -> str | None: ...
    @property
    def exception(self) -> Exception | None: ...

# These four are made by an episode with a record.
class RecordedEpisode:
    @property
    def number(self) -> int: ...
    @property
    def parent(self) -> int | None: ...
    @property
    def state(self) -> int: ...

class RecordedState:
    @property
    def number(self) -> int: ...
    @property
    def parent(self) -> int | None: ...
    @property
    def origin(self) -> Literal["start", "statement", "elsewhere"]: ...

class RecordedEvent:
    @property
    def kind(self) -> Literal["sql", "rewind", "reset", "branch"]: ...
    @property
    def episode(self) -> int: ...
    @property
    def left(self) -> int: ...
    @property
    def reached(self) -> int: ...
    @property
    def branch(self) -> int | None: ...
    @property
    def statement(self) -> str | None: ...
    @property
    def has_params(self) -> bool | None: ...
    @property
    def ended(
        self,
    ) -> Literal["done", "refused", "deadline", "quota", "limit", "error"] | None: ...
    @property
    def finished(self) -> bool | None: ...
    @property
    def error(self) -> str | None: ...
    @property
    def code(self) -> int | None: ...
    @property
    def message(self) -> str | None: ...
    @property
    def seconds(self) -> float | None: ...
    @property
    def counted(self) -> bool | None: ...

class Record:
    @property
    def episodes(self) -> tuple[RecordedEpisode, ...]: ...
    @property
    def states(self) -> tuple[RecordedState, ...]: ...
    @property
    def events(self) -> tuple[RecordedEvent, ...]: ...
    @property
    def left_out(self) -> int: ...
    def to_dict(self) -> dict[str, Any]: ...
    def to_mermaid(self, *, max_text: int = 60) -> str: ...
    def to_dot(self, *, max_text: int = 60) -> str: ...

class Episode:
    def __init__(self, environment: Environment) -> None: ...
    @property
    def environment(self) -> Environment: ...
    def sql(self, statement: str, params: Params = None) -> list[tuple[Value, ...]]: ...
    def sql_preview(
        self,
        statement: str,
        params: Params = None,
        *,
        max_rows: int = 100,
        max_bytes: int = 1_048_576,
    ) -> QueryPreview: ...
    def checkpoint(self) -> Snapshot: ...
    def branch(self) -> Self: ...
    def rewind(self, snapshot: Snapshot) -> None: ...
    def reset(self) -> None: ...
    def record(self, *, max_events: int = 10_000) -> Record: ...
    def diff(self) -> Diff: ...
    def stats(self) -> Stats: ...
