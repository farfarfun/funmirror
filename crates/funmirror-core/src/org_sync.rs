//! Two-phase concurrent organization sync pipeline.
//!
//! - **Phase 1 (detect)**: runs at high concurrency (`detect_workers`, default
//!   `max(workers * 4, 16)`) performing cheap read-only commit SHA checks.
//! - **Phase 2 (sync)**: runs at throttled concurrency (`workers`, default `8`)
//!   performing destination repo creation, `git clone` + `git push`, and optional
//!   release mirroring.

use std::collections::{BTreeMap, HashMap};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use log::info;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::error::{MirrorError, Result};
use crate::platforms::make_platform;
use crate::repo_sync::{detect_repo, sync_repo, SyncContext};
use crate::state::{load_state, save_state, state_namespace};
use crate::types::{
    DetectOutcome, MirrorConfig, MirrorSummary, RepoRef, StateEntry, SyncResult, SyncStatus,
};

/// Below this many explicit repo names, querying each repo's default branch
/// individually beats paging the entire organization listing.
const LIST_INSTEAD_OF_ASKING: usize = 4;

/// Options controlling `sync_org`.
#[derive(Debug, Clone)]
pub struct OrgSyncOptions {
    pub repo_names: Vec<String>,
    pub num_workers: usize,
    pub num_detect_workers: Option<usize>,
    pub state: BTreeMap<String, StateEntry>,
    pub incremental: bool,
}

impl Default for OrgSyncOptions {
    fn default() -> Self {
        Self {
            repo_names: Vec::new(),
            num_workers: 8,
            num_detect_workers: None,
            state: BTreeMap::new(),
            incremental: false,
        }
    }
}

async fn resolve_named(ctx: &SyncContext, src_org: &str, names: &[String]) -> Result<Vec<RepoRef>> {
    let mut listed: HashMap<String, RepoRef> = HashMap::new();
    if names.len() >= LIST_INSTEAD_OF_ASKING {
        for repo in ctx.src.list_repos(src_org).await? {
            listed.insert(repo.name.clone(), repo);
        }
    }

    let mut resolved = Vec::with_capacity(names.len());
    for name in names {
        if let Some(hit) = listed.get(name) {
            resolved.push(hit.clone());
        } else {
            let branch = ctx
                .src
                .default_branch(src_org, name)
                .await?
                .unwrap_or_else(|| "master".to_string());
            resolved.push(RepoRef::new(name.clone(), branch));
        }
    }
    Ok(resolved)
}

fn record_result(summary: &mut MirrorSummary, done: &mut usize, result: SyncResult) {
    *done += 1;
    let detail = if result.detail.is_empty() {
        String::new()
    } else {
        format!(" ({})", result.detail)
    };
    info!(
        "[{done}/{}] {}: {}{detail}",
        summary.total, result.repo, result.status
    );
    match result.status {
        SyncStatus::Mirrored => summary.mirrored.push(result.repo.clone()),
        SyncStatus::Skipped => summary.skipped.push(result.repo.clone()),
        SyncStatus::Failed => summary.failed.push(result.repo.clone()),
    }
    if result.status != SyncStatus::Failed {
        if let Some(ref src_sha) = result.src_sha {
            summary.state_updates.insert(
                result.repo.clone(),
                StateEntry {
                    src_sha: src_sha.clone(),
                    dst_sha: result.dst_sha.clone(),
                },
            );
        }
    }
    summary.results.push(result);
}

/// Sync every repository in `src_org` to `dst_org` (or only `opts.repo_names`)
/// using the two-phase detect -> sync async pipeline.
pub async fn sync_org(
    ctx: Arc<SyncContext>,
    src_org: &str,
    dst_org: &str,
    opts: OrgSyncOptions,
) -> Result<MirrorSummary> {
    // Reject incompatible release platform pairs up front rather than failing once per repo.
    if ctx.sync_releases {
        if !ctx.src.reads_releases() {
            return Err(MirrorError::InvalidConfig(format!(
                "{} cannot be a release source",
                ctx.src.name()
            )));
        }
        if !ctx.dst.writes_releases() {
            return Err(MirrorError::InvalidConfig(format!(
                "{} cannot be a release destination",
                ctx.dst.name()
            )));
        }
    }

    let repos = if opts.repo_names.is_empty() {
        ctx.src.list_repos(src_org).await?
    } else {
        resolve_named(&ctx, src_org, &opts.repo_names).await?
    };

    let total = repos.len();
    let sync_workers = opts.num_workers.max(1);
    let detect_workers = opts
        .num_detect_workers
        .unwrap_or_else(|| (sync_workers * 4).max(16))
        .max(1);

    // Phase 1: high-concurrency detect.
    let detect_sem = Arc::new(Semaphore::new(detect_workers));
    let state = Arc::new(opts.state);
    let src_org_owned = src_org.to_string();
    let dst_org_owned = dst_org.to_string();
    let incremental = opts.incremental;

    let mut detect_set = JoinSet::new();
    for repo in repos {
        let sem = Arc::clone(&detect_sem);
        let ctx = Arc::clone(&ctx);
        let state = Arc::clone(&state);
        let src_org = src_org_owned.clone();
        let dst_org = dst_org_owned.clone();
        detect_set.spawn(async move {
            let _permit = sem.acquire_owned().await.expect("semaphore not closed");
            let entry = state.get(&repo.name);
            detect_repo(repo, &src_org, &dst_org, &ctx, entry, incremental).await
        });
    }

    let mut to_sync = Vec::new();
    let mut terminal = Vec::new();
    while let Some(joined) = detect_set.join_next().await {
        let detected =
            joined.map_err(|e| MirrorError::Other(format!("detect task panicked: {e}")))?;
        match detected.outcome {
            DetectOutcome::Sync {
                src_sha,
                git_up_to_date,
            } => to_sync.push((detected.repo, src_sha, git_up_to_date)),
            DetectOutcome::Terminal(result) => terminal.push(result),
        }
    }

    // Phase 2: throttled sync.
    let mut summary = MirrorSummary {
        total,
        ..MirrorSummary::default()
    };
    let mut done = 0usize;

    if !to_sync.is_empty() {
        let sync_sem = Arc::new(Semaphore::new(sync_workers));
        let mut sync_set = JoinSet::new();
        for (repo, src_sha, git_up_to_date) in to_sync {
            let sem = Arc::clone(&sync_sem);
            let ctx = Arc::clone(&ctx);
            let src_org = src_org_owned.clone();
            let dst_org = dst_org_owned.clone();
            sync_set.spawn(async move {
                let _permit = sem.acquire_owned().await.expect("semaphore not closed");
                sync_repo(&repo, &src_org, &dst_org, &ctx, src_sha, git_up_to_date).await
            });
        }
        while let Some(joined) = sync_set.join_next().await {
            let result =
                joined.map_err(|e| MirrorError::Other(format!("sync task panicked: {e}")))?;
            record_result(&mut summary, &mut done, result);
        }
    }

    for result in terminal {
        record_result(&mut summary, &mut done, result);
    }

    Ok(summary)
}

/// High-level async entry point: construct platforms, load incremental state,
/// run the two-phase pipeline, and persist confirmed state updates.
pub async fn mirror_org(config: &MirrorConfig) -> Result<MirrorSummary> {
    let src = make_platform(&config.src_platform_config(), config.timeout_secs)?;
    let dst = make_platform(&config.dst_platform_config(), config.timeout_secs)?;

    let workdir = tempfile::Builder::new().prefix("funmirror-").tempdir()?;
    let mut ctx = SyncContext::new(src, dst, workdir.path().to_path_buf());
    ctx.force = config.force;
    ctx.sync_releases = config.sync_releases;
    ctx.release_limit = config.release_limit;
    ctx.prune_releases = config.prune_releases;

    let namespace = state_namespace(
        config.src_platform.as_str(),
        &config.src_org,
        config.dst_platform.as_str(),
        &config.dst_org,
    );
    let state = match &config.state_file {
        Some(path) => load_state(path, &namespace)?,
        None => BTreeMap::new(),
    };

    let summary = sync_org(
        Arc::new(ctx),
        &config.src_org,
        &config.dst_org,
        OrgSyncOptions {
            repo_names: config.repo_names.clone(),
            num_workers: config.workers,
            num_detect_workers: config.detect_workers,
            state,
            incremental: config.incremental,
        },
    )
    .await?;

    if let Some(path) = &config.state_file {
        save_state(path, &namespace, &summary.state_updates)?;
    }

    Ok(summary)
}

/// Synchronous wrapper around [`mirror_org`] using a multi-threaded Tokio runtime.
pub fn mirror_org_blocking(config: &MirrorConfig) -> Result<MirrorSummary> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(mirror_org(config))
}

/// Append the one-line summary to a `GITHUB_STEP_SUMMARY` file.
pub fn append_github_step_summary(path: &Path, summary: &MirrorSummary) -> Result<()> {
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(file, "{}", summary.format_summary())?;
    Ok(())
}

/// Append `mirrored`/`skipped`/`failed`/`total` key-value lines to `GITHUB_OUTPUT`.
pub fn append_github_output(path: &Path, summary: &MirrorSummary) -> Result<()> {
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(file, "mirrored={}", summary.mirrored.len())?;
    writeln!(file, "skipped={}", summary.skipped.len())?;
    writeln!(file, "failed={}", summary.failed.len())?;
    writeln!(file, "total={}", summary.total)?;
    Ok(())
}
