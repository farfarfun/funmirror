//! Single-repository detect and sync logic (clone + force-push + optional releases).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use log::error;
use tokio::process::Command;

use crate::error::{MirrorError, Result};
use crate::platforms::Platform;
use crate::release_sync::sync_releases_with_prune;
use crate::retry::retry_async;
use crate::types::{DetectOutcome, DetectResult, RepoRef, StateEntry, SyncResult, SyncStatus};

/// Shared execution context for detecting and syncing repositories.
pub struct SyncContext {
    pub src: Arc<dyn Platform>,
    pub dst: Arc<dyn Platform>,
    pub force: bool,
    pub sync_releases: bool,
    pub release_limit: usize,
    pub prune_releases: bool,
    pub workdir: PathBuf,
    pub retry_attempts: usize,
    pub retry_delay: Duration,
}

impl SyncContext {
    /// Construct a context with standard defaults (`force = true`, 3 retries, 5s backoff).
    pub fn new(src: Arc<dyn Platform>, dst: Arc<dyn Platform>, workdir: PathBuf) -> Self {
        Self {
            src,
            dst,
            force: true,
            sync_releases: false,
            release_limit: 0,
            prune_releases: false,
            workdir,
            retry_attempts: 3,
            retry_delay: Duration::from_secs(5),
        }
    }
}

/// RAII cleanup guard for a cloned repository directory.
struct DirCleanup(PathBuf);

impl Drop for DirCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Run a `git` command with non-interactive environment and capture stdout/stderr.
async fn run_git(
    args: &[&str],
    cwd: Option<&Path>,
    extra_env: &HashMap<String, String>,
) -> Result<String> {
    let mut cmd = Command::new("git");
    cmd.args(args);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    cmd.env_remove("GIT_ASKPASS");
    cmd.env_remove("SSH_ASKPASS");
    for (k, v) in extra_env {
        cmd.env(k, v);
    }

    let output = cmd.output().await?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(MirrorError::Git {
            cmd: format!("git {}", args.join(" ")),
            status: output.status.code(),
            stderr,
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Phase 1: cheap, read-only check for whether `repo` needs phase-2 work.
///
/// - **Incremental mode**: queries only `src.branch_sha`. If it matches
///   `state_entry.src_sha`, skips without querying `dst`; otherwise hands straight
///   to phase 2 without querying `dst`.
/// - **Full mode**: queries both `src` and `dst`, ignoring `state_entry` for the
///   skip/sync decision.
/// - When `ctx.sync_releases` is enabled, an up-to-date repo is still handed to
///   phase 2 with `git_up_to_date = true` so releases/assets are checked without
///   re-cloning the git repo.
pub async fn detect_repo(
    repo: RepoRef,
    src_org: &str,
    dst_org: &str,
    ctx: &SyncContext,
    state_entry: Option<&StateEntry>,
    incremental: bool,
) -> DetectResult {
    let name = repo.name.clone();
    let branch = if repo.default_branch.is_empty() {
        "master"
    } else {
        repo.default_branch.as_str()
    };

    let up_to_date = |src_sha: Option<String>, dst_sha: Option<String>, reason: &str| {
        if ctx.sync_releases {
            DetectResult {
                repo: repo.clone(),
                outcome: DetectOutcome::Sync {
                    src_sha,
                    git_up_to_date: true,
                },
            }
        } else {
            DetectResult {
                repo: repo.clone(),
                outcome: DetectOutcome::Terminal(
                    SyncResult::new(name.clone(), SyncStatus::Skipped)
                        .with_detail(reason)
                        .with_shas(src_sha, dst_sha),
                ),
            }
        }
    };

    let src_sha = match ctx.src.branch_sha(src_org, &name, branch).await {
        Ok(sha) => sha,
        Err(err) => {
            error!("{name}: detect failed: {err}");
            return DetectResult {
                repo,
                outcome: DetectOutcome::Terminal(
                    SyncResult::new(name, SyncStatus::Failed).with_detail(err.to_string()),
                ),
            };
        }
    };

    if incremental {
        if let (Some(entry), Some(ref sha)) = (state_entry, &src_sha) {
            if sha == &entry.src_sha {
                return up_to_date(
                    Some(sha.clone()),
                    entry.dst_sha.clone(),
                    "unchanged since last sync (incremental)",
                );
            }
        }
        return DetectResult {
            repo,
            outcome: DetectOutcome::Sync {
                src_sha,
                git_up_to_date: false,
            },
        };
    }

    let dst_sha = match ctx.dst.branch_sha(dst_org, &name, branch).await {
        Ok(sha) => sha,
        Err(err) => {
            error!("{name}: detect failed: {err}");
            return DetectResult {
                repo,
                outcome: DetectOutcome::Terminal(
                    SyncResult::new(name, SyncStatus::Failed).with_detail(err.to_string()),
                ),
            };
        }
    };

    if let (Some(ref s), Some(ref d)) = (&src_sha, &dst_sha) {
        if s == d {
            return up_to_date(Some(s.clone()), Some(d.clone()), "up to date");
        }
    }

    DetectResult {
        repo,
        outcome: DetectOutcome::Sync {
            src_sha,
            git_up_to_date: false,
        },
    }
}

/// Phase 2: ensure destination repo exists, clone+push (unless `git_up_to_date`),
/// and optionally mirror releases & attachments.
pub async fn sync_repo(
    repo: &RepoRef,
    src_org: &str,
    dst_org: &str,
    ctx: &SyncContext,
    src_sha: Option<String>,
    git_up_to_date: bool,
) -> SyncResult {
    let name = &repo.name;

    let mut result = if git_up_to_date {
        SyncResult::new(name, SyncStatus::Skipped)
            .with_detail("up to date")
            .with_shas(src_sha.clone(), src_sha.clone())
    } else {
        match async {
            ctx.dst.ensure_repo(dst_org, name).await?;
            clone_and_push(name, src_org, dst_org, ctx).await
        }
        .await
        {
            Ok(mut res) => {
                res.src_sha = src_sha.clone();
                if res.status == SyncStatus::Mirrored {
                    res.dst_sha = src_sha;
                }
                res
            }
            Err(err) => {
                error!("{name}: sync failed: {err}");
                return SyncResult::new(name, SyncStatus::Failed).with_detail(err.to_string());
            }
        }
    };

    if !ctx.sync_releases || result.status == SyncStatus::Failed {
        return result;
    }

    // Strictly after the push: destination releases require tags to already exist.
    let released = match sync_releases_with_prune(
        name,
        src_org,
        dst_org,
        ctx.src.as_ref(),
        ctx.dst.as_ref(),
        ctx.release_limit,
        ctx.prune_releases,
        Some(ctx.workdir.as_path()),
    )
    .await
    {
        Ok(summary) => summary,
        Err(err) => {
            error!("{name}: release sync failed: {err}");
            // Deliberately omit state shas so the next run retries this repo.
            return SyncResult::new(name, SyncStatus::Failed)
                .with_detail(format!("releases: {err}"));
        }
    };

    let note = released.describe();
    if released.changed() {
        result.status = SyncStatus::Mirrored;
        let base = if result.detail == "up to date" {
            ""
        } else {
            result.detail.as_str()
        };
        result.detail = if base.is_empty() {
            note
        } else {
            format!("{base}, {note}")
        };
    } else if !note.is_empty() {
        result.detail = if result.detail.is_empty() {
            note
        } else {
            format!("{}, {note}", result.detail)
        };
    }

    result
}

/// Clone `src_org/name` and push all branches + tags to `dst_org/name`.
async fn clone_and_push(
    name: &str,
    src_org: &str,
    dst_org: &str,
    ctx: &SyncContext,
) -> Result<SyncResult> {
    let mut env = ctx.src.git_env();
    env.extend(ctx.dst.git_env());

    std::fs::create_dir_all(&ctx.workdir)?;
    let repo_dir = ctx.workdir.join(name);
    let _ = std::fs::remove_dir_all(&repo_dir);
    let _cleanup = DirCleanup(repo_dir.clone());

    let clone_url = ctx.src.clone_url(src_org, name);
    let repo_dir_str = repo_dir.to_string_lossy().into_owned();

    retry_async(ctx.retry_attempts, ctx.retry_delay, || {
        let clone_url = clone_url.clone();
        let repo_dir_str = repo_dir_str.clone();
        let env = env.clone();
        async move {
            let _ = std::fs::remove_dir_all(&repo_dir_str);
            run_git(&["clone", "--quiet", &clone_url, &repo_dir_str], None, &env).await?;
            Ok(())
        }
    })
    .await?;

    run_git(
        &["remote", "set-head", "origin", "-d"],
        Some(&repo_dir),
        &env,
    )
    .await?;

    let rev = run_git(&["rev-list", "-n", "1", "--all"], Some(&repo_dir), &env).await?;
    if rev.trim().is_empty() {
        return Ok(SyncResult::new(name, SyncStatus::Skipped).with_detail("empty repo"));
    }

    let dst_url = ctx.dst.push_url(dst_org, name);
    run_git(&["remote", "add", "dst", &dst_url], Some(&repo_dir), &env).await?;

    let mut push_args = vec![
        "push",
        "dst",
        "refs/remotes/origin/*:refs/heads/*",
        "--tags",
        "--prune",
    ];
    if ctx.force {
        push_args.push("-f");
    }

    retry_async(ctx.retry_attempts, ctx.retry_delay, || {
        let push_args = push_args.clone();
        let repo_dir = repo_dir.clone();
        let env = env.clone();
        async move {
            run_git(&push_args, Some(&repo_dir), &env).await?;
            Ok(())
        }
    })
    .await?;

    Ok(SyncResult::new(name, SyncStatus::Mirrored))
}
