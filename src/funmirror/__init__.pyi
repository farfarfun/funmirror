from typing import Any

__version__: str

class ReleasesUnsupported(RuntimeError): ...

class MirrorConfig:
    src_platform: str
    dst_platform: str
    src_org: str
    dst_org: str
    src_token: str
    dst_token: str
    src_key_file: str
    dst_key_file: str
    src_endpoint: str
    dst_endpoint: str
    repo_names: list[str]
    workers: int
    detect_workers: int | None
    force: bool
    state_file: str | None
    incremental: bool
    sync_releases: bool
    release_limit: int
    prune_releases: bool
    timeout: int

    def __init__(
        self,
        src_platform: str,
        dst_platform: str,
        src_org: str,
        dst_org: str,
        *,
        src_token: str = "",
        dst_token: str = "",
        src_key_file: str = "",
        dst_key_file: str = "",
        src_endpoint: str = "",
        dst_endpoint: str = "",
        repo_names: list[str] | None = None,
        workers: int = 8,
        detect_workers: int | None = None,
        force: bool = True,
        state_file: str | None = None,
        incremental: bool = False,
        sync_releases: bool = False,
        release_limit: int = 0,
        prune_releases: bool = False,
        timeout: int = 30,
    ) -> None: ...

class RepoResult:
    @property
    def repo(self) -> str: ...
    @property
    def status(self) -> str: ...
    @property
    def detail(self) -> str: ...
    @property
    def src_sha(self) -> str | None: ...
    @property
    def dst_sha(self) -> str | None: ...
    def to_dict(self) -> dict[str, Any]: ...

SyncResult = RepoResult

class MirrorSummary:
    @property
    def total(self) -> int: ...
    @property
    def mirrored(self) -> list[str]: ...
    @property
    def skipped(self) -> list[str]: ...
    @property
    def failed(self) -> list[str]: ...
    @property
    def results(self) -> list[RepoResult]: ...
    @property
    def summary(self) -> str: ...
    @property
    def ok(self) -> bool: ...
    @property
    def state_updates(self) -> dict[str, dict[str, str | None]]: ...
    def to_dict(self) -> dict[str, Any]: ...

class ReleaseSyncSummary:
    @property
    def releases_created(self) -> int: ...
    @property
    def assets_uploaded(self) -> int: ...
    @property
    def releases_checked(self) -> int: ...
    @property
    def releases_deleted(self) -> int: ...
    def __init__(
        self,
        releases_created: int = 0,
        assets_uploaded: int = 0,
        releases_checked: int = 0,
        releases_deleted: int = 0,
    ) -> None: ...
    def describe(self) -> str: ...
    def __bool__(self) -> bool: ...

def mirror_org(
    config: MirrorConfig | None = None,
    *,
    src_platform: str | None = None,
    dst_platform: str | None = None,
    src_org: str | None = None,
    dst_org: str | None = None,
    src_token: str = "",
    dst_token: str = "",
    src_key_file: str = "",
    dst_key_file: str = "",
    src_endpoint: str = "",
    dst_endpoint: str = "",
    repo_names: list[str] | None = None,
    workers: int = 8,
    detect_workers: int | None = None,
    force: bool = True,
    state_file: str | None = None,
    incremental: bool = False,
    sync_releases: bool = False,
    release_limit: int = 0,
    prune_releases: bool = False,
    timeout: int = 30,
) -> MirrorSummary: ...

def sync_repo(
    src_platform: str,
    dst_platform: str,
    src_org: str,
    dst_org: str,
    repo_name: str,
    *,
    default_branch: str = "master",
    src_token: str = "",
    dst_token: str = "",
    src_key_file: str = "",
    dst_key_file: str = "",
    src_endpoint: str = "",
    dst_endpoint: str = "",
    force: bool = True,
    sync_releases: bool = False,
    release_limit: int = 0,
    prune_releases: bool = False,
    timeout: int = 30,
    src_sha: str | None = None,
    git_up_to_date: bool = False,
) -> RepoResult: ...

def sync_releases(
    repo_name: str,
    src_org: str,
    dst_org: str,
    *,
    src_platform: str = "github",
    dst_platform: str = "gitee",
    src_token: str = "",
    dst_token: str = "",
    src_key_file: str = "",
    dst_key_file: str = "",
    src_endpoint: str = "",
    dst_endpoint: str = "",
    limit: int = 0,
    prune: bool = False,
    timeout: int = 30,
) -> ReleaseSyncSummary: ...

def state_namespace(
    src_platform: str,
    src_org: str,
    dst_platform: str,
    dst_org: str,
) -> str: ...

def load_state(path: str, namespace: str) -> dict[str, dict[str, str | None]]: ...

def save_state(
    path: str,
    namespace: str,
    updates: dict[str, dict[str, str | None]],
) -> None: ...

__all__ = [
    "MirrorConfig",
    "MirrorSummary",
    "ReleaseSyncSummary",
    "ReleasesUnsupported",
    "RepoResult",
    "SyncResult",
    "__version__",
    "load_state",
    "mirror_org",
    "save_state",
    "state_namespace",
    "sync_releases",
    "sync_repo",
]
