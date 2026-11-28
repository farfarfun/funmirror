//! GitLab REST API v4 platform.

use std::time::Duration;

use async_trait::async_trait;
use log::info;
use reqwest::header::{HeaderMap, HeaderValue};
use serde::Deserialize;
use serde_json::json;

use crate::error::{MirrorError, Result};
use crate::platforms::{build_http_client, encode_path_component, Platform};
use crate::types::RepoRef;

/// GitLab hosting platform client (supports self-hosted endpoints).
pub struct GitLabPlatform {
    token: String,
    scheme: String,
    host: String,
    api_base: String,
    git_base: Option<String>,
    timeout: Duration,
    client: reqwest::Client,
}

#[derive(Deserialize)]
struct GlProject {
    path: String,
    default_branch: Option<String>,
}

#[derive(Deserialize)]
struct GlProjectMeta {
    default_branch: Option<String>,
}

#[derive(Deserialize)]
struct GlBranch {
    commit: Option<GlCommit>,
}

#[derive(Deserialize)]
struct GlCommit {
    id: Option<String>,
}

#[derive(Deserialize)]
struct GlGroup {
    id: u64,
}

impl GitLabPlatform {
    pub fn new(token: String, endpoint: String, timeout: Duration) -> Result<Self> {
        let raw = if endpoint.is_empty() {
            "gitlab.com"
        } else {
            endpoint.trim_end_matches('/')
        };
        let (scheme, host) = if let Some(rest) = raw.strip_prefix("http://") {
            ("http".to_string(), rest.to_string())
        } else if let Some(rest) = raw.strip_prefix("https://") {
            ("https".to_string(), rest.to_string())
        } else {
            ("https".to_string(), raw.to_string())
        };
        let api_base = format!("{scheme}://{host}/api/v4");
        Ok(Self {
            token,
            scheme,
            host,
            api_base,
            git_base: None,
            timeout,
            client: build_http_client()?,
        })
    }

    pub fn api_base(&self) -> &str {
        &self.api_base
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
            if let Ok(val) = HeaderValue::from_str(&self.token) {
                headers.insert("PRIVATE-TOKEN", val);
            }
        }
        headers
    }

    fn project_path(org: &str, repo: &str) -> String {
        encode_path_component(&format!("{org}/{repo}"))
    }

    async fn group_id(&self, org: &str) -> Result<u64> {
        let url = format!("{}/groups/{}", self.api_base, encode_path_component(org));
        let resp = self
            .client
            .get(&url)
            .headers(self.auth_headers())
            .timeout(self.timeout)
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(MirrorError::Api {
                platform: "GitLab".to_string(),
                status: status.as_u16(),
                message: text,
            });
        }
        let body: GlGroup = resp.json().await?;
        Ok(body.id)
    }
}

#[async_trait]
impl Platform for GitLabPlatform {
    fn name(&self) -> &'static str {
        "gitlab"
    }

    async fn list_repos(&self, org: &str) -> Result<Vec<RepoRef>> {
        let mut repos = Vec::new();
        let mut page = 1u32;
        loop {
            let url = format!(
                "{}/groups/{}/projects",
                self.api_base,
                encode_path_component(org)
            );
            let resp = self
                .client
                .get(&url)
                .query(&[
                    ("include_subgroups", "false".to_string()),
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
                    platform: "GitLab".to_string(),
                    status: status.as_u16(),
                    message: text,
                });
            }
            let items: Vec<GlProject> = resp.json().await?;
            if items.is_empty() {
                break;
            }
            for item in items {
                repos.push(RepoRef::new(
                    item.path,
                    item.default_branch.unwrap_or_else(|| "master".to_string()),
                ));
            }
            page += 1;
        }
        Ok(repos)
    }

    async fn default_branch(&self, org: &str, repo: &str) -> Result<Option<String>> {
        let url = format!(
            "{}/projects/{}",
            self.api_base,
            Self::project_path(org, repo)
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
        let body: GlProjectMeta = resp.json().await?;
        Ok(body.default_branch)
    }

    async fn branch_sha(&self, org: &str, repo: &str, branch: &str) -> Result<Option<String>> {
        let url = format!(
            "{}/projects/{}/repository/branches/{}",
            self.api_base,
            Self::project_path(org, repo),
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
        let body: GlBranch = resp.json().await?;
        Ok(body.commit.and_then(|c| c.id))
    }

    async fn ensure_repo(&self, org: &str, repo: &str) -> Result<()> {
        let check_url = format!(
            "{}/projects/{}",
            self.api_base,
            Self::project_path(org, repo)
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
                platform: "GitLab".to_string(),
                status,
                message: format!("unexpected status checking {org}/{repo}: {text}"),
            });
        }

        info!("{repo}: doesn't exist on GitLab, creating");
        let namespace_id = self.group_id(org).await?;
        let create_url = format!("{}/projects", self.api_base);
        let resp = self
            .client
            .post(&create_url)
            .headers(self.auth_headers())
            .json(&json!({
                "name": repo,
                "path": repo,
                "namespace_id": namespace_id,
            }))
            .timeout(self.timeout)
            .send()
            .await?;
        let status = resp.status().as_u16();
        if status == 201 {
            return Ok(());
        }
        let text = resp.text().await.unwrap_or_default();
        if status == 400 && text.contains("has already been taken") {
            info!("{repo}: already existed on GitLab (race), continuing");
            return Ok(());
        }
        Err(MirrorError::Api {
            platform: "GitLab".to_string(),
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
                "{}://oauth2:{}@{}/{org}/{repo}.git",
                self.scheme, self.token, self.host
            )
        } else {
            format!("{}://{}/{org}/{repo}.git", self.scheme, self.host)
        }
    }

    fn push_url(&self, org: &str, repo: &str) -> String {
        self.clone_url(org, repo)
    }
}
