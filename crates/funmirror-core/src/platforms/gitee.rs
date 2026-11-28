//! Gitee REST API v5 platform with WAF throttling and parallel `git ls-remote` head lookups.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use log::{debug, info};
use reqwest::multipart::{Form, Part};
use serde::Deserialize;
use tokio::process::Command;
use tokio::sync::{Mutex, Semaphore};
use tokio_util::io::ReaderStream;

use crate::error::{MirrorError, Result};
use crate::platforms::{build_http_client, encode_path_component, Platform};
use crate::retry::retry_async;
use crate::types::{Release, ReleaseAsset, RepoRef};

const DEFAULT_API: &str = "https://gitee.com/api/v5";

/// Gitee hosting platform client (supports writing releases & attachments).
pub struct GiteePlatform {
    token: String,
    ssh_key_file: String,
    api_base: String,
    git_base: Option<String>,
    timeout: Duration,
    client: reqwest::Client,
    /// Serializes REST calls behind a minimum gap to stay clear of Gitee's WAF.
    throttle: Mutex<Option<Instant>>,
    min_interval: Duration,
    /// Bounds concurrent `git ls-remote` ref lookups (8 slots).
    git_slots: Arc<Semaphore>,
    retry_delay: Duration,
    post_create_delay: Duration,
}

#[derive(Deserialize)]
struct GiteeRepo {
    name: String,
    default_branch: Option<String>,
}

#[derive(Deserialize)]
struct GiteeRelease {
    id: serde_json::Value,
}

#[derive(Deserialize)]
struct GiteeAsset {
    id: serde_json::Value,
    name: String,
    size: Option<i64>,
}

fn id_to_string(val: &serde_json::Value) -> String {
    match val {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

impl GiteePlatform {
    pub fn new(token: String, ssh_key_file: String, timeout: Duration) -> Result<Self> {
        Ok(Self {
            token,
            ssh_key_file,
            api_base: DEFAULT_API.to_string(),
            git_base: None,
            timeout,
            client: build_http_client()?,
            throttle: Mutex::new(None),
            min_interval: Duration::from_millis(500),
            git_slots: Arc::new(Semaphore::new(8)),
            retry_delay: Duration::from_secs(2),
            post_create_delay: Duration::from_secs(2),
        })
    }

    pub fn with_api_base(mut self, api_base: impl Into<String>) -> Self {
        self.api_base = api_base.into().trim_end_matches('/').to_string();
        self
    }

    pub fn with_git_base(mut self, git_base: impl Into<String>) -> Self {
        self.git_base = Some(git_base.into().trim_end_matches('/').to_string());
        self
    }

    /// Override the minimum gap between REST calls (primarily for fast unit tests).
    pub fn with_min_interval(mut self, min_interval: Duration) -> Self {
        self.min_interval = min_interval;
        self
    }

    /// Override retry and post-create delays (primarily for fast unit tests).
    pub fn with_delays(mut self, retry_delay: Duration, post_create_delay: Duration) -> Self {
        self.retry_delay = retry_delay;
        self.post_create_delay = post_create_delay;
        self
    }

    /// Execute a REST request under the WAF throttling lock.
    async fn send_throttled(&self, req: reqwest::RequestBuilder) -> Result<reqwest::Response> {
        let mut last = self.throttle.lock().await;
        if let Some(prev) = *last {
            let elapsed = prev.elapsed();
            if elapsed < self.min_interval {
                tokio::time::sleep(self.min_interval - elapsed).await;
            }
        }
        let result = req.send().await;
        *last = Some(Instant::now());
        Ok(result?)
    }

    async fn repo_exists(&self, org: &str, repo: &str) -> Result<bool> {
        let url = format!(
            "{}/repos/{}/{}",
            self.api_base,
            encode_path_component(org),
            encode_path_component(repo)
        );
        let req = self
            .client
            .get(&url)
            .query(&[("access_token", self.token.as_str())])
            .timeout(self.timeout);
        let resp = self.send_throttled(req).await?;
        let status = resp.status().as_u16();
        if status == 200 {
            return Ok(true);
        }
        if status == 404 {
            return Ok(false);
        }
        let text = resp.text().await.unwrap_or_default();
        Err(MirrorError::Api {
            platform: "Gitee".to_string(),
            status,
            message: format!("unexpected status checking {org}/{repo}: {text}"),
        })
    }

    async fn create_repo(&self, org: &str, repo: &str) -> Result<()> {
        let url = format!(
            "{}/orgs/{}/repos",
            self.api_base,
            encode_path_component(org)
        );
        let req = self
            .client
            .post(&url)
            .form(&[("name", repo), ("access_token", self.token.as_str())])
            .timeout(self.timeout);
        let resp = self.send_throttled(req).await?;
        let status = resp.status().as_u16();
        if status == 201 {
            // Gitee needs a moment before a newly created repo is ready to receive a push.
            if !self.post_create_delay.is_zero() {
                tokio::time::sleep(self.post_create_delay).await;
            }
            return Ok(());
        }
        let text = resp.text().await.unwrap_or_default();
        if status == 422 && text.contains("已存在同地址仓库") {
            info!("{repo}: already existed on Gitee (race), continuing");
            return Ok(());
        }
        Err(MirrorError::Api {
            platform: "Gitee".to_string(),
            status,
            message: format!("failed to create {org}/{repo}: {text}"),
        })
    }

    async fn release_by_tag(&self, org: &str, repo: &str, tag: &str) -> Result<Option<String>> {
        let url = format!(
            "{}/repos/{}/{}/releases/tags/{}",
            self.api_base,
            encode_path_component(org),
            encode_path_component(repo),
            encode_path_component(tag)
        );
        let req = self
            .client
            .get(&url)
            .query(&[("access_token", self.token.as_str())])
            .timeout(self.timeout);
        let resp = self.send_throttled(req).await?;
        let status = resp.status().as_u16();
        if status == 404 {
            return Ok(None);
        }
        if status != 200 {
            let text = resp.text().await.unwrap_or_default();
            return Err(MirrorError::Api {
                platform: "Gitee".to_string(),
                status,
                message: format!("unexpected status reading release {tag} of {org}/{repo}: {text}"),
            });
        }
        let body: GiteeRelease = resp.json().await?;
        Ok(Some(id_to_string(&body.id)))
    }
}

#[async_trait]
impl Platform for GiteePlatform {
    fn name(&self) -> &'static str {
        "gitee"
    }

    fn writes_releases(&self) -> bool {
        true
    }

    async fn list_repos(&self, org: &str) -> Result<Vec<RepoRef>> {
        let mut repos = Vec::new();
        let mut page = 1u32;
        loop {
            let url = format!(
                "{}/orgs/{}/repos",
                self.api_base,
                encode_path_component(org)
            );
            let page_str = page.to_string();
            let req = self
                .client
                .get(&url)
                .query(&[
                    ("access_token", self.token.as_str()),
                    ("per_page", "100"),
                    ("page", page_str.as_str()),
                ])
                .timeout(self.timeout);
            let resp = self.send_throttled(req).await?;
            let status = resp.status();
            if !status.is_success() {
                let text = resp.text().await.unwrap_or_default();
                return Err(MirrorError::Api {
                    platform: "Gitee".to_string(),
                    status: status.as_u16(),
                    message: text,
                });
            }
            let items: Vec<GiteeRepo> = resp.json().await?;
            if items.is_empty() {
                break;
            }
            for item in items {
                repos.push(RepoRef::new(
                    item.name,
                    item.default_branch.unwrap_or_else(|| "master".to_string()),
                ));
            }
            page += 1;
        }
        Ok(repos)
    }

    async fn default_branch(&self, org: &str, repo: &str) -> Result<Option<String>> {
        let url = format!(
            "{}/repos/{}/{}",
            self.api_base,
            encode_path_component(org),
            encode_path_component(repo)
        );
        let req = self
            .client
            .get(&url)
            .query(&[("access_token", self.token.as_str())])
            .timeout(self.timeout);
        let resp = self.send_throttled(req).await?;
        if resp.status().as_u16() != 200 {
            return Ok(None);
        }
        let body: GiteeRepo = resp.json().await?;
        Ok(body.default_branch)
    }

    /// Head commit of `org/repo`'s `branch`, read over the git transport.
    ///
    /// Uses `git ls-remote` (8 parallel slots) instead of the throttled REST
    /// API so full-sync detection does not wait 0.5s per repo behind the WAF.
    async fn branch_sha(&self, org: &str, repo: &str, branch: &str) -> Result<Option<String>> {
        let _permit = self
            .git_slots
            .acquire()
            .await
            .map_err(|e| MirrorError::Other(e.to_string()))?;

        let mut cmd = Command::new("git");
        cmd.args([
            "-c",
            "credential.helper=",
            "ls-remote",
            &self.clone_url(org, repo),
            &format!("refs/heads/{branch}"),
        ]);
        cmd.env("GIT_TERMINAL_PROMPT", "0");
        cmd.env_remove("GIT_ASKPASS");
        cmd.env_remove("SSH_ASKPASS");
        for (k, v) in self.git_env() {
            cmd.env(k, v);
        }

        let output = match tokio::time::timeout(Duration::from_secs(60), cmd.output()).await {
            Ok(Ok(out)) => out,
            Ok(Err(err)) => {
                debug!("{repo}: ls-remote spawn failed: {err}");
                return Ok(None);
            }
            Err(_) => {
                debug!("{repo}: ls-remote timed out");
                return Ok(None);
            }
        };

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            debug!("{repo}: ls-remote failed: {}", stderr.trim());
            return Ok(None);
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        Ok(stdout.split_whitespace().next().map(str::to_string))
    }

    async fn ensure_repo(&self, org: &str, repo: &str) -> Result<()> {
        let exists = retry_async(3, self.retry_delay, || self.repo_exists(org, repo)).await?;
        if exists {
            return Ok(());
        }
        info!("{repo}: doesn't exist on Gitee, creating");
        self.create_repo(org, repo).await
    }

    fn clone_url(&self, org: &str, repo: &str) -> String {
        if let Some(base) = &self.git_base {
            return format!("{base}/{org}/{repo}.git");
        }
        format!("git@gitee.com:{org}/{repo}.git")
    }

    fn push_url(&self, org: &str, repo: &str) -> String {
        self.clone_url(org, repo)
    }

    fn git_env(&self) -> HashMap<String, String> {
        let mut env = HashMap::new();
        if self.ssh_key_file.is_empty() {
            return env;
        }
        env.insert(
            "GIT_SSH_COMMAND".to_string(),
            format!(
                "ssh -i {} -o StrictHostKeyChecking=no -o IdentitiesOnly=yes -o BatchMode=yes",
                self.ssh_key_file
            ),
        );
        env
    }

    async fn ensure_release(
        &self,
        org: &str,
        repo: &str,
        release: &Release,
    ) -> Result<(String, bool)> {
        if let Some(id) = retry_async(3, self.retry_delay, || {
            self.release_by_tag(org, repo, &release.tag)
        })
        .await?
        {
            return Ok((id, false));
        }

        let url = format!(
            "{}/repos/{}/{}/releases",
            self.api_base,
            encode_path_component(org),
            encode_path_component(repo)
        );
        let name = if release.name.is_empty() {
            release.tag.as_str()
        } else {
            release.name.as_str()
        };
        // Gitee rejects an empty body outright ("发行版的描述不能为空").
        let body = if !release.body.is_empty() {
            release.body.as_str()
        } else if !release.name.is_empty() {
            release.name.as_str()
        } else {
            release.tag.as_str()
        };
        let target_commitish = if release.target_commitish.is_empty() {
            "master"
        } else {
            release.target_commitish.as_str()
        };
        let prerelease = if release.prerelease { "true" } else { "false" };

        let req = self
            .client
            .post(&url)
            .form(&[
                ("access_token", self.token.as_str()),
                ("tag_name", release.tag.as_str()),
                ("name", name),
                ("body", body),
                ("prerelease", prerelease),
                ("target_commitish", target_commitish),
            ])
            .timeout(self.timeout);
        let resp = self.send_throttled(req).await?;
        let status = resp.status().as_u16();
        if status == 200 || status == 201 {
            let created: GiteeRelease = resp.json().await?;
            return Ok((id_to_string(&created.id), true));
        }
        let text = resp.text().await.unwrap_or_default();
        if status == 400 || status == 422 {
            if let Some(id) = self.release_by_tag(org, repo, &release.tag).await? {
                return Ok((id, false));
            }
        }
        Err(MirrorError::Api {
            platform: "Gitee".to_string(),
            status,
            message: format!(
                "failed to create release {} on {org}/{repo}: {text}",
                release.tag
            ),
        })
    }

    async fn release_assets(
        &self,
        org: &str,
        repo: &str,
        release_id: &str,
    ) -> Result<Vec<ReleaseAsset>> {
        let url = format!(
            "{}/repos/{}/{}/releases/{}/attach_files",
            self.api_base,
            encode_path_component(org),
            encode_path_component(repo),
            encode_path_component(release_id)
        );
        let req = self
            .client
            .get(&url)
            .query(&[("access_token", self.token.as_str()), ("per_page", "100")])
            .timeout(self.timeout);
        let resp = self.send_throttled(req).await?;
        let status = resp.status().as_u16();
        if status == 404 {
            return Ok(Vec::new());
        }
        if !resp.status().is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(MirrorError::Api {
                platform: "Gitee".to_string(),
                status,
                message: text,
            });
        }
        let items: Vec<GiteeAsset> = resp.json().await?;
        Ok(items
            .into_iter()
            .map(|a| ReleaseAsset {
                name: a.name,
                size: a.size.unwrap_or(-1),
                download_url: String::new(),
                id: id_to_string(&a.id),
            })
            .collect())
    }

    async fn upload_asset(
        &self,
        org: &str,
        repo: &str,
        release_id: &str,
        path: &Path,
    ) -> Result<()> {
        let url = format!(
            "{}/repos/{}/{}/releases/{}/attach_files",
            self.api_base,
            encode_path_component(org),
            encode_path_component(repo),
            encode_path_component(release_id)
        );
        let filename = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("asset")
            .to_string();
        let file = tokio::fs::File::open(path).await?;
        let len = file.metadata().await?.len();
        let stream = ReaderStream::new(file);
        let body = reqwest::Body::wrap_stream(stream);
        let file_part = Part::stream_with_length(body, len).file_name(filename.clone());
        let form = Form::new()
            .text("access_token", self.token.clone())
            .part("file", file_part);

        let upload_timeout = self.timeout.max(Duration::from_secs(600));
        let req = self
            .client
            .post(&url)
            .multipart(form)
            .timeout(upload_timeout);
        let resp = self.send_throttled(req).await?;
        let status = resp.status().as_u16();
        if status == 200 || status == 201 {
            return Ok(());
        }
        let text = resp.text().await.unwrap_or_default();
        Err(MirrorError::Api {
            platform: "Gitee".to_string(),
            status,
            message: format!(
                "failed to upload {filename} to release {release_id} of {org}/{repo}: {text}"
            ),
        })
    }

    async fn delete_asset(
        &self,
        org: &str,
        repo: &str,
        release_id: &str,
        asset: &ReleaseAsset,
    ) -> Result<()> {
        let url = format!(
            "{}/repos/{}/{}/releases/{}/attach_files/{}",
            self.api_base,
            encode_path_component(org),
            encode_path_component(repo),
            encode_path_component(release_id),
            encode_path_component(&asset.id)
        );
        let req = self
            .client
            .delete(&url)
            .query(&[("access_token", self.token.as_str())])
            .timeout(self.timeout);
        let resp = self.send_throttled(req).await?;
        let status = resp.status().as_u16();
        if matches!(status, 200 | 204 | 404) {
            return Ok(());
        }
        let text = resp.text().await.unwrap_or_default();
        Err(MirrorError::Api {
            platform: "Gitee".to_string(),
            status,
            message: format!(
                "failed to delete attachment {} from release {release_id} of {org}/{repo}: {text}",
                asset.name
            ),
        })
    }
}
