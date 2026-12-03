//! Hosting platform trait and implementations (GitHub, Gitee, GitLab, GitCode, CNB, Codeup).

pub mod cnb;
pub mod codeup;
pub mod gitcode;
pub mod gitee;
pub mod github;
pub mod gitlab;

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

use crate::error::{MirrorError, Result};
use crate::types::{PlatformConfig, PlatformKind, Release, ReleaseAsset, RepoRef};

pub use cnb::CnbPlatform;
pub use codeup::CodeupPlatform;
pub use gitcode::GitCodePlatform;
pub use gitee::GiteePlatform;
pub use github::GitHubPlatform;
pub use gitlab::GitLabPlatform;

/// One hosting platform's repo/branch/clone/release capabilities.
///
/// Each platform owns its auth, HTTP client, and quirks (rate limits, WAFs,
/// transport optimizations); sync logic stays platform-agnostic by going
/// strictly through this trait.
#[async_trait]
pub trait Platform: Send + Sync {
    /// Lowercase platform identifier (`"github"`, `"gitee"`, `"gitlab"`, `"gitcode"`).
    fn name(&self) -> &'static str;

    /// Whether this platform can read releases and download release assets.
    fn reads_releases(&self) -> bool {
        false
    }

    /// Whether this platform can create releases and upload/delete assets.
    fn writes_releases(&self) -> bool {
        false
    }

    /// Whether this platform can delete entire releases (for pruning stale mirrored releases).
    fn deletes_releases(&self) -> bool {
        false
    }

    /// List all repositories in `org` along with their default branch.
    async fn list_repos(&self, org: &str) -> Result<Vec<RepoRef>>;

    /// Default branch name for `org/repo`, or `None` if it does not exist.
    async fn default_branch(&self, org: &str, repo: &str) -> Result<Option<String>>;

    /// Latest commit SHA of `org/repo`'s `branch`, or `None` if missing.
    async fn branch_sha(&self, org: &str, repo: &str, branch: &str) -> Result<Option<String>>;

    /// Idempotent: ensure `org/repo` exists on this platform, creating it if missing.
    async fn ensure_repo(&self, org: &str, repo: &str) -> Result<()>;

    /// Git URL for cloning `org/repo`, including any required credentials.
    fn clone_url(&self, org: &str, repo: &str) -> String;

    /// Git URL for pushing `org/repo`, including any required credentials.
    fn push_url(&self, org: &str, repo: &str) -> String;

    /// Extra environment variables needed by `git` subprocesses (e.g. `GIT_SSH_COMMAND`).
    fn git_env(&self) -> HashMap<String, String> {
        HashMap::new()
    }

    // --- release mirroring, source side -------------------------------------

    /// Published releases of `org/repo`, newest first (drafts excluded).
    async fn list_releases(&self, _org: &str, _repo: &str) -> Result<Vec<Release>> {
        Err(MirrorError::ReleasesUnsupported(format!(
            "{} cannot read releases",
            self.name()
        )))
    }

    /// Stream `asset` to `dest_path`.
    async fn download_asset(&self, _asset: &ReleaseAsset, _dest_path: &Path) -> Result<()> {
        Err(MirrorError::ReleasesUnsupported(format!(
            "{} cannot read releases",
            self.name()
        )))
    }

    // --- release mirroring, destination side --------------------------------

    /// Idempotent: ensure a release for `release.tag` exists.
    ///
    /// Returns `(release_id, created)`.
    async fn ensure_release(
        &self,
        _org: &str,
        _repo: &str,
        _release: &Release,
    ) -> Result<(String, bool)> {
        Err(MirrorError::ReleasesUnsupported(format!(
            "{} cannot write releases",
            self.name()
        )))
    }

    /// Attachments already present on `release_id`.
    async fn release_assets(
        &self,
        _org: &str,
        _repo: &str,
        _release_id: &str,
    ) -> Result<Vec<ReleaseAsset>> {
        Err(MirrorError::ReleasesUnsupported(format!(
            "{} cannot write releases",
            self.name()
        )))
    }

    /// Upload the local file at `path` as an attachment to `release_id`.
    async fn upload_asset(
        &self,
        _org: &str,
        _repo: &str,
        _release_id: &str,
        _path: &Path,
    ) -> Result<()> {
        Err(MirrorError::ReleasesUnsupported(format!(
            "{} cannot write releases",
            self.name()
        )))
    }

    /// Delete a previously uploaded attachment so a changed one can replace it.
    async fn delete_asset(
        &self,
        _org: &str,
        _repo: &str,
        _release_id: &str,
        _asset: &ReleaseAsset,
    ) -> Result<()> {
        Err(MirrorError::ReleasesUnsupported(format!(
            "{} cannot write releases",
            self.name()
        )))
    }

    /// Delete an entire release on the destination (used when `--prune-releases` is enabled).
    async fn delete_release(&self, _org: &str, _repo: &str, _release_id: &str) -> Result<()> {
        Err(MirrorError::ReleasesUnsupported(format!(
            "{} cannot delete releases",
            self.name()
        )))
    }
}

/// Build the shared reqwest client with rustls roots and a descriptive User-Agent.
pub(crate) fn build_http_client() -> Result<reqwest::Client> {
    let client = reqwest::Client::builder()
        .user_agent(concat!("funmirror/", env!("CARGO_PKG_VERSION")))
        .build()?;
    Ok(client)
}

/// Percent-encode a single path component (equivalent to Python's `urllib.parse.quote(s, safe="")`).
pub(crate) fn encode_path_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        let unreserved = byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~');
        if unreserved {
            out.push(byte as char);
        } else {
            use std::fmt::Write;
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// Construct a concrete `Platform` from `PlatformConfig`.
pub fn make_platform(config: &PlatformConfig, timeout_secs: u64) -> Result<Arc<dyn Platform>> {
    let timeout = Duration::from_secs(timeout_secs.max(1));
    match config.kind {
        PlatformKind::GitHub => {
            let mut p = GitHubPlatform::new(config.token.clone(), timeout)?;
            if let Some(api_base) = &config.api_base {
                p = p.with_api_base(api_base.clone());
            }
            if let Some(git_base) = &config.git_base {
                p = p.with_git_base(git_base.clone());
            }
            Ok(Arc::new(p))
        }
        PlatformKind::Gitee => {
            if config.key_file.is_empty() {
                return Err(MirrorError::InvalidConfig(
                    "gitee requires a --src-key-file/--dst-key-file (SSH key for push)".to_string(),
                ));
            }
            let mut p = GiteePlatform::new(config.token.clone(), config.key_file.clone(), timeout)?;
            if let Some(api_base) = &config.api_base {
                p = p.with_api_base(api_base.clone());
            }
            if let Some(git_base) = &config.git_base {
                p = p.with_git_base(git_base.clone());
            }
            Ok(Arc::new(p))
        }
        PlatformKind::GitLab => {
            let endpoint = if config.endpoint.is_empty() {
                "gitlab.com".to_string()
            } else {
                config.endpoint.clone()
            };
            let mut p = GitLabPlatform::new(config.token.clone(), endpoint, timeout)?;
            if let Some(api_base) = &config.api_base {
                p = p.with_api_base(api_base.clone());
            }
            if let Some(git_base) = &config.git_base {
                p = p.with_git_base(git_base.clone());
            }
            Ok(Arc::new(p))
        }
        PlatformKind::GitCode => {
            let mut p = GitCodePlatform::new(config.token.clone(), timeout)?;
            if let Some(api_base) = &config.api_base {
                p = p.with_api_base(api_base.clone());
            }
            if let Some(git_base) = &config.git_base {
                p = p.with_git_base(git_base.clone());
            }
            Ok(Arc::new(p))
        }
        PlatformKind::Cnb => {
            let mut p =
                CnbPlatform::with_endpoint(config.token.clone(), &config.endpoint, timeout)?;
            if let Some(api_base) = &config.api_base {
                p = p.with_api_base(api_base.clone());
            }
            if let Some(git_base) = &config.git_base {
                p = p.with_git_base(git_base.clone());
            }
            Ok(Arc::new(p))
        }
        PlatformKind::Codeup => {
            let mut p =
                CodeupPlatform::new(config.token.clone(), config.endpoint.clone(), timeout)?;
            if let Some(api_base) = &config.api_base {
                p = p.with_api_base(api_base.clone());
            }
            if let Some(git_base) = &config.git_base {
                p = p.with_git_base(git_base.clone());
            }
            Ok(Arc::new(p))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn factory_builds_all_platforms() {
        assert_eq!(
            make_platform(&PlatformConfig::new(PlatformKind::GitHub), 30)
                .unwrap()
                .name(),
            "github"
        );

        let mut gitee_cfg = PlatformConfig::new(PlatformKind::Gitee);
        gitee_cfg.token = "t".to_string();
        assert!(make_platform(&gitee_cfg, 30).is_err());
        gitee_cfg.key_file = "/tmp/key".to_string();
        assert_eq!(make_platform(&gitee_cfg, 30).unwrap().name(), "gitee");

        let mut gitlab_cfg = PlatformConfig::new(PlatformKind::GitLab);
        gitlab_cfg.endpoint = "gitlab.example.com".to_string();
        assert_eq!(make_platform(&gitlab_cfg, 30).unwrap().name(), "gitlab");

        assert_eq!(
            make_platform(&PlatformConfig::new(PlatformKind::GitCode), 30)
                .unwrap()
                .name(),
            "gitcode"
        );

        assert_eq!(
            make_platform(&PlatformConfig::new(PlatformKind::Cnb), 30)
                .unwrap()
                .name(),
            "cnb"
        );

        let mut codeup_cfg = PlatformConfig::new(PlatformKind::Codeup);
        codeup_cfg.endpoint = "farfarfun-cn-hangzhou.devops.aliyuncs.com".to_string();
        assert_eq!(make_platform(&codeup_cfg, 30).unwrap().name(), "codeup");
    }

    #[test]
    fn encode_path_component_matches_python_quote() {
        assert_eq!(encode_path_component("group/repo"), "group%2Frepo");
        assert_eq!(encode_path_component("a/b/c-1_2.3~"), "a%2Fb%2Fc-1_2.3~");
    }
}
