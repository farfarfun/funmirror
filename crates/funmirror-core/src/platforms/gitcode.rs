//! GitCode REST API v5 platform.

use std::time::Duration;

use async_trait::async_trait;
use log::info;
use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION};
use serde::Deserialize;
use serde_json::json;

use crate::error::{MirrorError, Result};
use crate::platforms::{build_http_client, encode_path_component, Platform};
use crate::types::RepoRef;

const DEFAULT_API: &str = "https://api.gitcode.com/api/v5";

/// GitCode hosting platform client.
pub struct GitCodePlatform {
    token: String,
    api_base: String,
    git_base: Option<String>,
    timeout: Duration,
    client: reqwest::Client,
}

#[derive(Deserialize)]
struct GcRepo {
    name: String,
    default_branch: Option<String>,
}

#[derive(Deserialize)]
struct GcRepoMeta {
    default_branch: Option<String>,
}

#[derive(Deserialize)]
struct GcBranch {
    commit: Option<GcCommit>,
}

#[derive(Deserialize)]
struct GcCommit {
    id: Option<String>,
}

impl GitCodePlatform {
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
            if let Ok(val) = HeaderValue::from_str(&format!("Bearer {}", self.token)) {
                headers.insert(AUTHORIZATION, val);
            }
        }
        headers
    }
}

#[async_trait]
impl Platform for GitCodePlatform {
    fn name(&self) -> &'static str {
        "gitcode"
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
                    platform: "GitCode".to_string(),
                    status: status.as_u16(),
                    message: text,
                });
            }
            let items: Vec<GcRepo> = resp.json().await?;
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
        let body: GcRepoMeta = resp.json().await?;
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
        let body: GcBranch = resp.json().await?;
        Ok(body.commit.and_then(|c| c.id))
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
                platform: "GitCode".to_string(),
                status,
                message: format!("unexpected status checking {org}/{repo}: {text}"),
            });
        }

        info!("{repo}: doesn't exist on GitCode, creating");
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
        if status == 200 || status == 201 {
            return Ok(());
        }
        let text = resp.text().await.unwrap_or_default();
        let lower = text.to_ascii_lowercase();
        if matches!(status, 400 | 409 | 422)
            && (lower.contains("already exist") || text.contains("已存在"))
        {
            info!("{repo}: already existed on GitCode (race), continuing");
            return Ok(());
        }
        Err(MirrorError::Api {
            platform: "GitCode".to_string(),
            status,
            message: format!("failed to create {org}/{repo}: {text}"),
        })
    }

    fn clone_url(&self, org: &str, repo: &str) -> String {
        if let Some(base) = &self.git_base {
            return format!("{base}/{org}/{repo}.git");
        }
        if !self.token.is_empty() {
            format!("https://oauth2:{}@gitcode.com/{org}/{repo}.git", self.token)
        } else {
            format!("https://gitcode.com/{org}/{repo}.git")
        }
    }

    fn push_url(&self, org: &str, repo: &str) -> String {
        self.clone_url(org, repo)
    }
}
