from os import PathLike
from typing import Literal

from . import Database, Diff, Params, Snapshot, Value

# The policies an environment takes: every one but "trusted".
Policy = Literal["read_only", "dml", "dml_ddl"]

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
    ) -> Environment: ...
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
    ) -> Environment: ...
    @property
    def database(self) -> Database: ...
    @property
    def base(self) -> Snapshot: ...
    def episode(self) -> Episode: ...

class Episode:
    def __init__(self, environment: Environment) -> None: ...
    @property
    def environment(self) -> Environment: ...
    def sql(self, statement: str, params: Params = None) -> list[tuple[Value, ...]]: ...
    def checkpoint(self) -> Snapshot: ...
    def rewind(self, snapshot: Snapshot) -> None: ...
    def reset(self) -> None: ...
    def diff(self) -> Diff: ...
