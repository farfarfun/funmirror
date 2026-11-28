"""funmirror —— 跨平台 Git 仓库与 Release 并发镜像工具（Rust 核心 + PyO3 包装）。

本模块仅做再导出，核心实现在 Rust 扩展 ``funmirror._funmirror`` 中，Python 侧零运行时依赖。
原生命令行工具通过 cargo / apt / brew / GitHub Release 分发。
"""

from ._funmirror import (
    MirrorConfig,
    MirrorSummary,
    ReleaseSyncSummary,
    ReleasesUnsupported,
    RepoResult,
    __version__,
    load_state,
    mirror_org,
    save_state,
    state_namespace,
    sync_releases,
    sync_repo,
)

# 兼容别名
SyncResult = RepoResult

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
