//! GitHub REST API platform.

use std::path::Path;
use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
use log::info;
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, AUTHORIZATION};
use serde::Deserialize;
use serde_json::json;
use tokio::io::AsyncWriteExt;

use crate::error::{MirrorError, Result};
use crate::platforms::{build_http_client, encode_path_component, Platform};
use crate::types::{Release, ReleaseAsset, RepoRef};

const DEFAULT_API: &str = "https://api.github.com";

/// GitHub hosting platform client (supports reading releases & assets).
pub struct GitHubPlatform {
    token: String,
    api_base: String,
    git_base: Option<String>,
    timeout: Duration,
    client: reqwest::Client,
}

#[derive(Deserialize)]
struct GhRepo {
    name: String,
    default_branch: Option<String>,
}

#[derive(Deserialize)]
struct GhBranch {
    commit: Option<GhCommit>,
}

#[derive(Deserialize)]
struct GhCommit {
    sha: Option<String>,
}

#[derive(Deserialize)]
struct GhRelease {
    #[serde(default)]
    id: serde_json::Value,
    tag_name: String,
    name: Option<String>,
    body: Option<String>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    target_commitish: Option<String>,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

#[derive(Deserialize)]
struct GhAsset {
    name: String,
    size: Option<i64>,
    url: String,
}

impl GitHubPlatform {
    pub fn new(token: String, timeout: Duration) -> Result<Self> {
        Ok(Self {
            token,
            api_base: DEFAULT_API.to_string(),
            git_base: None,
            timeout,
            client: build_http_client()?,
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

    fn auth_headers(&self) -> HeaderMap {
        let mut headers = HeaderMap::new();
        if !self.token.is_empty() {
            if let Ok(val) = HeaderValue::from_str(&format!("token {}", self.token)) {
                headers.insert(AUTHORIZATION, val);
            }
        }
        headers
    }
}

#[async_trait]
impl Platform for GitHubPlatform {
    fn name(&self) -> &'static str {
        "github"
    }

    fn reads_releases(&self) -> bool {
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
            let resp = self
                .client
                .get(&url)
                .query(&[
                    ("type", "all".to_string()),
                    ("per_page", "100".to_string()),
                    ("page", page.to_string()),
                ])
                .headers(self.auth_headers())
                .timeout(self.timeout)
                .send()
                .await?;
            let status = resp.status();
            if !status.is_success() {
                let text = resp.text().await.unwrap_or_default();
                return Err(MirrorError::Api {
                    platform: "GitHub".to_string(),
                    status: status.as_u16(),
                    message: text,
                });
            }
            let items: Vec<GhRepo> = resp.json().await?;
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
        let resp = self
            .client
            .get(&url)
            .headers(self.auth_headers())
            .timeout(self.timeout)
            .send()
            .await?;
        if resp.status().as_u16() != 200 {
            return Ok(None);
        }
        let body: GhRepo = resp.json().await?;
        Ok(body.default_branch)
    }

    async fn branch_sha(&self, org: &str, repo: &str, branch: &str) -> Result<Option<String>> {
        let url = format!(
            "{}/repos/{}/{}/branches/{}",
            self.api_base,
            encode_path_component(org),
            encode_path_component(repo),
            encode_path_component(branch)
        );
        let resp = self
            .client
            .get(&url)
            .headers(self.auth_headers())
            .timeout(self.timeout)
            .send()
            .await?;
        if resp.status().as_u16() != 200 {
            return Ok(None);
        }
        let body: GhBranch = resp.json().await?;
        Ok(body.commit.and_then(|c| c.sha))
    }

    async fn ensure_repo(&self, org: &str, repo: &str) -> Result<()> {
        let check_url = format!(
            "{}/repos/{}/{}",
            self.api_base,
            encode_path_component(org),
            encode_path_component(repo)
        );
        let resp = self
            .client
            .get(&check_url)
            .headers(self.auth_headers())
            .timeout(self.timeout)
            .send()
            .await?;
        let status = resp.status().as_u16();
        if status == 200 {
            return Ok(());
        }
        if status != 404 {
            let text = resp.text().await.unwrap_or_default();
            return Err(MirrorError::Api {
                platform: "GitHub".to_string(),
                status,
                message: format!("unexpected status checking {org}/{repo}: {text}"),
            });
        }

        info!("{repo}: doesn't exist on GitHub, creating");
        let create_url = format!(
            "{}/orgs/{}/repos",
            self.api_base,
            encode_path_component(org)
        );
        let resp = self
            .client
            .post(&create_url)
            .headers(self.auth_headers())
            .json(&json!({ "name": repo }))
            .timeout(self.timeout)
            .send()
            .await?;
        let status = resp.status().as_u16();
        if status == 201 {
            return Ok(());
        }
        let text = resp.text().await.unwrap_or_default();
        if status == 422 && text.contains("already exists") {
            return Ok(());
        }
        Err(MirrorError::Api {
            platform: "GitHub".to_string(),
            status,
            message: format!("failed to create {org}/{repo}: {text}"),
        })
    }

    fn clone_url(&self, org: &str, repo: &str) -> String {
        if let Some(base) = &self.git_base {
            return format!("{base}/{org}/{repo}.git");
        }
        if !self.token.is_empty() {
            format!(
                "https://x-access-token:{}@github.com/{org}/{repo}.git",
                self.token
            )
        } else {
            format!("https://github.com/{org}/{repo}.git")
        }
    }

    fn push_url(&self, org: &str, repo: &str) -> String {
        self.clone_url(org, repo)
    }

    async fn list_releases(&self, org: &str, repo: &str) -> Result<Vec<Release>> {
        let mut releases = Vec::new();
        let mut page = 1u32;
        loop {
            let url = format!(
                "{}/repos/{}/{}/releases",
                self.api_base,
                encode_path_component(org),
                encode_path_component(repo)
            );
            let resp = self
                .client
                .get(&url)
                .query(&[("per_page", "100".to_string()), ("page", page.to_string())])
                .headers(self.auth_headers())
                .timeout(self.timeout)
                .send()
                .await?;
            let status = resp.status().as_u16();
            // A repo with releases disabled 404s here; that's "no releases",
            // not a failure worth taking the whole repo's sync down.
            if status == 404 {
                return Ok(Vec::new());
            }
            if !resp.status().is_success() {
                let text = resp.text().await.unwrap_or_default();
                return Err(MirrorError::Api {
                    platform: "GitHub".to_string(),
                    status,
                    message: text,
                });
            }
            let items: Vec<GhRelease> = resp.json().await?;
            if items.is_empty() {
                break;
            }
            for item in items {
                if item.draft {
                    continue;
                }
                let assets = item
                    .assets
                    .into_iter()
                    .map(|a| ReleaseAsset {
                        name: a.name,
                        size: a.size.unwrap_or(-1),
                        // API URL (not browser_download_url) so private repos work;
                        // reqwest strips Authorization on cross-host redirects to S3.
                        download_url: a.url,
                        id: String::new(),
                    })
                    .collect();
                let release_id = match &item.id {
                    serde_json::Value::Null => String::new(),
                    serde_json::Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                releases.push(Release {
                    id: release_id,
                    tag: item.tag_name,
                    name: item.name.unwrap_or_default(),
                    body: item.body.unwrap_or_default(),
                    prerelease: item.prerelease,
                    target_commitish: item.target_commitish.unwrap_or_default(),
                    assets,
                });
            }
            page += 1;
        }
        Ok(releases)
    }

    async fn download_asset(&self, asset: &ReleaseAsset, dest_path: &Path) -> Result<()> {
        let mut headers = self.auth_headers();
        headers.insert(ACCEPT, HeaderValue::from_static("application/octet-stream"));
        let download_timeout = self.timeout.max(Duration::from_secs(300));
        let resp = self
            .client
            .get(&asset.download_url)
            .headers(headers)
            .timeout(download_timeout)
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(MirrorError::Api {
                platform: "GitHub".to_string(),
                status: status.as_u16(),
                message: format!("failed to download {}: {text}", asset.name),
            });
        }
        let mut file = tokio::fs::File::create(dest_path).await?;
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let bytes = chunk?;
            if !bytes.is_empty() {
                file.write_all(&bytes).await?;
            }
        }
        file.flush().await?;
        Ok(())
    }
}
