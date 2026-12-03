//! Core repository and release mirroring engine for `funmirror`.
//!
//! Shared by both the native `funmirror` CLI binary and the `funmirror` Python
//! extension module (`funmirror-py`).

pub mod error;
pub mod org_sync;
pub mod platforms;
pub mod release_sync;
pub mod repo_sync;
pub mod retry;
pub mod state;
pub mod types;

pub use error::{MirrorError, Result};
pub use org_sync::{
    append_github_output, append_github_step_summary, mirror_org, mirror_org_blocking, sync_org,
    OrgSyncOptions,
};
pub use platforms::{
    make_platform, CnbPlatform, CodeupPlatform, GitCodePlatform, GitHubPlatform, GitLabPlatform,
    GiteePlatform, Platform,
};
pub use release_sync::{sync_releases, sync_releases_with_prune};
pub use repo_sync::{detect_repo, sync_repo, SyncContext};
pub use state::{load_state, save_state, state_namespace};
pub use types::{
    DetectOutcome, DetectResult, MirrorConfig, MirrorSummary, PlatformConfig, PlatformKind,
    Release, ReleaseAsset, ReleaseSyncSummary, RepoRef, StateEntry, SyncResult, SyncStatus,
};
