//! Mirror one repository's releases and attachments from `src` to `dst`.
//!
//! Runs strictly *after* the git push so every tag already exists on the
//! destination before a release referencing that tag is created.

use std::collections::HashMap;
use std::path::Path;

use log::info;

use crate::error::Result;
use crate::platforms::Platform;
use crate::types::{ReleaseAsset, ReleaseSyncSummary};

/// Guard that deletes a staged asset file on drop so peak disk stays at one asset.
struct RemoveOnDrop(std::path::PathBuf);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Decide whether a source asset needs to be downloaded and uploaded.
///
/// Missing on destination -> upload.
/// Either side reports unknown size (`< 0`) -> match on name alone (skip).
/// Otherwise -> upload iff sizes differ.
pub(crate) fn needs_upload(src: &ReleaseAsset, dst: Option<&ReleaseAsset>) -> bool {
    let Some(dst) = dst else {
        return true;
    };
    if src.size < 0 || dst.size < 0 {
        return false;
    }
    src.size != dst.size
}

/// Mirror `repo`'s releases from `src_org` to `dst_org`.
///
/// `limit` caps how many of the most recent releases are considered (`0` means all).
/// Releases are processed oldest-first so an interrupted run leaves a contiguous
/// prefix of history. Assets are downloaded and uploaded one at a time, deleting
/// each local file immediately after upload.
pub async fn sync_releases(
    repo: &str,
    src_org: &str,
    dst_org: &str,
    src: &dyn Platform,
    dst: &dyn Platform,
    limit: usize,
    workdir: Option<&Path>,
) -> Result<ReleaseSyncSummary> {
    let mut summary = ReleaseSyncSummary::default();

    let mut releases = src.list_releases(src_org, repo).await?;
    if limit > 0 && releases.len() > limit {
        releases.truncate(limit);
    }
    if releases.is_empty() {
        return Ok(summary);
    }

    let prefix = format!("funmirror-rel-{repo}-");
    let staging = match workdir {
        Some(dir) => tempfile::Builder::new().prefix(&prefix).tempdir_in(dir)?,
        None => tempfile::Builder::new().prefix(&prefix).tempdir()?,
    };

    // Oldest first so an interrupted run leaves a contiguous prefix of history.
    for release in releases.iter().rev() {
        summary.releases_checked += 1;
        let (release_id, created) = dst.ensure_release(dst_org, repo, release).await?;
        let existing: HashMap<String, ReleaseAsset> = if created {
            summary.releases_created += 1;
            info!("{repo}: created release {} on {}", release.tag, dst.name());
            HashMap::new()
        } else {
            dst.release_assets(dst_org, repo, &release_id)
                .await?
                .into_iter()
                .map(|a| (a.name.clone(), a))
                .collect()
        };

        for asset in &release.assets {
            let current = existing.get(&asset.name);
            if !needs_upload(asset, current) {
                continue;
            }
            let local = staging.path().join(&asset.name);
            let _cleanup = RemoveOnDrop(local.clone());

            info!("{repo}: {}/{} -> {}", release.tag, asset.name, dst.name());
            src.download_asset(asset, &local).await?;
            if let Some(stale) = current {
                dst.delete_asset(dst_org, repo, &release_id, stale).await?;
            }
            dst.upload_asset(dst_org, repo, &release_id, &local).await?;
            summary.assets_uploaded += 1;
        }
    }

    Ok(summary)
}
