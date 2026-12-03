//! Core data structures shared across platforms, sync pipelines, CLI, and Python bindings.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::error::MirrorError;

/// Supported git hosting platforms.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlatformKind {
    GitHub,
    Gitee,
    GitLab,
    GitCode,
    Cnb,
    Codeup,
}

impl PlatformKind {
    /// All supported platform names in canonical order.
    pub const ALL: &'static [&'static str] =
        &["github", "gitee", "gitlab", "gitcode", "cnb", "codeup"];

    /// Lowercase platform identifier used in CLI flags and state namespaces.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::GitHub => "github",
            Self::Gitee => "gitee",
            Self::GitLab => "gitlab",
            Self::GitCode => "gitcode",
            Self::Cnb => "cnb",
            Self::Codeup => "codeup",
        }
    }
}

impl fmt::Display for PlatformKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for PlatformKind {
    type Err = MirrorError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "github" => Ok(Self::GitHub),
            "gitee" => Ok(Self::Gitee),
            "gitlab" => Ok(Self::GitLab),
            "gitcode" => Ok(Self::GitCode),
            "cnb" => Ok(Self::Cnb),
            "codeup" | "aliyun" => Ok(Self::Codeup),
            _ => Err(MirrorError::InvalidPlatform(s.to_string())),
        }
    }
}

/// Configuration for constructing a hosting platform client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlatformConfig {
    pub kind: PlatformKind,
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub key_file: String,
    #[serde(default)]
    pub endpoint: String,
    /// Optional API base URL override (used for self-hosted/testing setups).
    #[serde(default)]
    pub api_base: Option<String>,
    /// Optional git clone/push URL base override (used in tests).
    #[serde(default)]
    pub git_base: Option<String>,
}

impl PlatformConfig {
    /// Create a minimal platform config with defaults for optional fields.
    pub fn new(kind: PlatformKind) -> Self {
        Self {
            kind,
            token: String::new(),
            key_file: String::new(),
            endpoint: String::new(),
            api_base: None,
            git_base: None,
        }
    }
}

/// Reference to a repository and its default branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoRef {
    pub name: String,
    pub default_branch: String,
}

impl RepoRef {
    pub fn new(name: impl Into<String>, default_branch: impl Into<String>) -> Self {
        let branch = default_branch.into();
        Self {
            name: name.into(),
            default_branch: if branch.is_empty() {
                "master".to_string()
            } else {
                branch
            },
        }
    }
}

/// One file attached to a release.
///
/// `size` is `-1` when the platform does not report it; callers then fall back
/// to matching on name alone rather than assuming a size of `0`. `id` is the
/// platform's handle for the attachment, needed to delete it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseAsset {
    pub name: String,
    pub size: i64,
    pub download_url: String,
    pub id: String,
}

impl ReleaseAsset {
    pub fn new(name: impl Into<String>, size: i64) -> Self {
        Self {
            name: name.into(),
            size,
            download_url: String::new(),
            id: String::new(),
        }
    }
}

/// A published release on a hosting platform.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Release {
    #[serde(default)]
    pub id: String,
    pub tag: String,
    pub name: String,
    pub body: String,
    pub prerelease: bool,
    pub target_commitish: String,
    pub assets: Vec<ReleaseAsset>,
}

impl Release {
    pub fn new(tag: impl Into<String>) -> Self {
        Self {
            id: String::new(),
            tag: tag.into(),
            name: String::new(),
            body: String::new(),
            prerelease: false,
            target_commitish: String::new(),
            assets: Vec::new(),
        }
    }
}

/// Persisted last-confirmed sync state for a single repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateEntry {
    pub src_sha: String,
    #[serde(default)]
    pub dst_sha: Option<String>,
}

/// Outcome status of mirroring one repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SyncStatus {
    Mirrored,
    Skipped,
    Failed,
}

impl SyncStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Mirrored => "mirrored",
            Self::Skipped => "skipped",
            Self::Failed => "failed",
        }
    }
}

impl fmt::Display for SyncStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Final result for a single repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncResult {
    pub repo: String,
    pub status: SyncStatus,
    pub detail: String,
    pub src_sha: Option<String>,
    pub dst_sha: Option<String>,
}

impl SyncResult {
    pub fn new(repo: impl Into<String>, status: SyncStatus) -> Self {
        Self {
            repo: repo.into(),
            status,
            detail: String::new(),
            src_sha: None,
            dst_sha: None,
        }
    }

    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = detail.into();
        self
    }

    pub fn with_shas(mut self, src_sha: Option<String>, dst_sha: Option<String>) -> Self {
        self.src_sha = src_sha;
        self.dst_sha = dst_sha;
        self
    }
}

/// Phase-1 (detect) outcome for one repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DetectOutcome {
    /// Nothing more to do; `SyncResult` is final (`skipped` or `failed`).
    Terminal(SyncResult),
    /// Repository needs phase-2 work, carrying confirmed `src_sha` forward.
    ///
    /// When `git_up_to_date` is `true`, refs already match and phase 2 skips
    /// clone+push, running only the release pass.
    Sync {
        src_sha: Option<String>,
        git_up_to_date: bool,
    },
}

/// Phase-1 (detect) result pairing a repo reference with its outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectResult {
    pub repo: RepoRef,
    pub outcome: DetectOutcome,
}

/// Summary of the release-mirroring pass for a single repository.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseSyncSummary {
    pub releases_created: usize,
    pub assets_uploaded: usize,
    pub releases_checked: usize,
    #[serde(default)]
    pub releases_deleted: usize,
}

impl ReleaseSyncSummary {
    /// Returns `true` when at least one release was created, pruned, or one asset uploaded.
    pub fn changed(&self) -> bool {
        self.releases_created > 0 || self.assets_uploaded > 0 || self.releases_deleted > 0
    }

    /// Human-readable one-line description matching historical `funmirror` logs.
    pub fn describe(&self) -> String {
        let mut bits = Vec::new();
        if self.releases_created > 0 {
            bits.push(format!("{} release(s)", self.releases_created));
        }
        if self.assets_uploaded > 0 {
            bits.push(format!("{} asset(s)", self.assets_uploaded));
        }
        if self.releases_deleted > 0 {
            bits.push(format!("{} pruned", self.releases_deleted));
        }
        if !bits.is_empty() {
            return bits.join(", ");
        }
        if self.releases_checked > 0 {
            return format!("{} release(s) already there", self.releases_checked);
        }
        String::new()
    }
}

/// High-level configuration for mirroring an organization (or subset of repos).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MirrorConfig {
    pub src_platform: PlatformKind,
    pub dst_platform: PlatformKind,
    pub src_org: String,
    pub dst_org: String,
    pub src_token: String,
    pub dst_token: String,
    pub src_key_file: String,
    pub dst_key_file: String,
    pub src_endpoint: String,
    pub dst_endpoint: String,
    pub repo_names: Vec<String>,
    pub workers: usize,
    pub detect_workers: Option<usize>,
    pub force: bool,
    pub state_file: Option<PathBuf>,
    pub incremental: bool,
    pub sync_releases: bool,
    pub release_limit: usize,
    #[serde(default)]
    pub prune_releases: bool,
    pub timeout_secs: u64,
}

impl MirrorConfig {
    /// Create a configuration with standard defaults (`workers = 8`, `force = true`, `timeout_secs = 30`).
    pub fn new(
        src_platform: PlatformKind,
        dst_platform: PlatformKind,
        src_org: impl Into<String>,
        dst_org: impl Into<String>,
    ) -> Self {
        Self {
            src_platform,
            dst_platform,
            src_org: src_org.into(),
            dst_org: dst_org.into(),
            src_token: String::new(),
            dst_token: String::new(),
            src_key_file: String::new(),
            dst_key_file: String::new(),
            src_endpoint: String::new(),
            dst_endpoint: String::new(),
            repo_names: Vec::new(),
            workers: 8,
            detect_workers: None,
            force: true,
            state_file: None,
            incremental: false,
            sync_releases: false,
            release_limit: 0,
            prune_releases: false,
            timeout_secs: 30,
        }
    }

    pub fn src_platform_config(&self) -> PlatformConfig {
        PlatformConfig {
            kind: self.src_platform,
            token: self.src_token.clone(),
            key_file: self.src_key_file.clone(),
            endpoint: self.src_endpoint.clone(),
            api_base: None,
            git_base: None,
        }
    }

    pub fn dst_platform_config(&self) -> PlatformConfig {
        PlatformConfig {
            kind: self.dst_platform,
            token: self.dst_token.clone(),
            key_file: self.dst_key_file.clone(),
            endpoint: self.dst_endpoint.clone(),
            api_base: None,
            git_base: None,
        }
    }
}

/// Aggregated result of an organization mirror run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MirrorSummary {
    pub total: usize,
    pub mirrored: Vec<String>,
    pub skipped: Vec<String>,
    pub failed: Vec<String>,
    pub results: Vec<SyncResult>,
    pub state_updates: BTreeMap<String, StateEntry>,
}

impl MirrorSummary {
    /// Format the canonical one-line summary printed to stdout and `GITHUB_STEP_SUMMARY`.
    pub fn format_summary(&self) -> String {
        format!(
            "Mirrored {}, skipped {}, failed {} (total {})",
            self.mirrored.len(),
            self.skipped.len(),
            self.failed.len(),
            self.total
        )
    }

    /// Returns `true` when zero repositories failed.
    pub fn is_ok(&self) -> bool {
        self.failed.is_empty()
    }
}
