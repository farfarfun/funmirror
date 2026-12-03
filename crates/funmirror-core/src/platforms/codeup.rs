//! Aliyun Yunxiao Codeup platform (Region edition & Central edition, HTTPS PAT auth).

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use log::info;
use reqwest::header::{HeaderMap, HeaderValue, CONTENT_TYPE};
use serde::Deserialize;
use serde_json::json;

use crate::error::{MirrorError, Result};
use crate::platforms::{build_http_client, encode_path_component, Platform};
use crate::retry::retry_async;
use crate::types::RepoRef;

const CENTRAL_API: &str = "https://openapi-rdc.aliyuncs.com";
const CENTRAL_GIT_HOST: &str = "codeup.aliyun.com";

/// Aliyun Yunxiao Codeup hosting platform client.
///
/// Supports both:
/// - **Region edition** (`--src-endpoint`/`--dst-endpoint` set to your dedicated domain,
///   e.g. `farfarfun-cn-hangzhou.devops.aliyuncs.com`), using `/oapi/v1/codeup/repositories...`
/// - **Central edition** (empty endpoint or `openapi-rdc.aliyuncs.com`), using
///   `/oapi/v1/codeup/organizations/{org}/repositories...`
///
/// For HTTPS Git authentication, pass `--src-token`/`--dst-token` as either
/// `"<https_username>:<yunxiao_pat>"` (recommended, since Codeup uses your HTTPS clone
/// username with the PAT) or a bare `"<yunxiao_pat>"` (defaults HTTPS username to `oauth2`).
pub struct CodeupPlatform {
    api_token: String,
    git_username: String,
    api_base: String,
    git_host: String,
    is_region: bool,
    git_base: Option<String>,
    timeout: Duration,
    client: reqwest::Client,
    retry_delay: Duration,
    /// Cached `httpUrlToRepository` per `(org, repo)` returned by Codeup OpenAPI.
    http_urls: Mutex<HashMap<(String, String), String>>,
}

#[derive(Deserialize)]
struct CodeupRepo {
    #[serde(default)]
    name: String,
    #[serde(default)]
    path: String,
    #[serde(default, alias = "path_with_namespace", alias = "pathWithNamespace")]
    path_with_namespace: String,
    #[serde(default, alias = "default_branch", alias = "defaultBranch")]
    default_branch: Option<String>,
    #[serde(
        default,
        alias = "http_url_to_repository",
        alias = "httpUrlToRepository"
    )]
    http_url_to_repository: String,
}

#[derive(Deserialize)]
struct CodeupBranch {
    commit: Option<CodeupCommit>,
}

#[derive(Deserialize)]
struct CodeupCommit {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    sha: Option<String>,
}

fn split_codeup_token(raw: &str) -> (String, String) {
    if let Some((user, tok)) = raw.split_once(':') {
        if !user.is_empty() && !tok.is_empty() {
            return (user.to_string(), tok.to_string());
        }
    }
    ("oauth2".to_string(), raw.to_string())
}

fn normalize_codeup_endpoint(endpoint: &str) -> (String, String, bool) {
    let trimmed = endpoint.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return (CENTRAL_API.to_string(), CENTRAL_GIT_HOST.to_string(), false);
    }
    let without_scheme = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or(trimmed);
    let scheme = if trimmed.starts_with("http://") {
        "http"
    } else {
        "https"
    };
    let is_central = without_scheme.eq_ignore_ascii_case("openapi-rdc.aliyuncs.com")
        || without_scheme.eq_ignore_ascii_case("codeup.aliyun.com");
    if is_central {
        return (CENTRAL_API.to_string(), CENTRAL_GIT_HOST.to_string(), false);
    }
    (
        format!("{scheme}://{without_scheme}"),
        without_scheme.to_string(),
        true,
    )
}

/// Unwrap either a raw JSON payload or a Yunxiao `{"result": ...}` envelope.
fn unwrap_result(value: serde_json::Value) -> serde_json::Value {
    if let serde_json::Value::Object(mut map) = value {
        if let Some(inner) = map.remove("result") {
            return inner;
        }
        return serde_json::Value::Object(map);
    }
    value
}

fn inject_https_credentials(raw_url: &str, username: &str, token: &str) -> String {
    if token.is_empty() {
        return raw_url.to_string();
    }
    let cred = format!(
        "{}:{}",
        encode_path_component(username),
        encode_path_component(token)
    );
    if let Some(rest) = raw_url.strip_prefix("https://") {
        let host_and_path = rest.split_once('@').map(|(_, r)| r).unwrap_or(rest);
        format!("https://{cred}@{host_and_path}")
    } else if let Some(rest) = raw_url.strip_prefix("http://") {
        let host_and_path = rest.split_once('@').map(|(_, r)| r).unwrap_or(rest);
        format!("http://{cred}@{host_and_path}")
    } else {
        raw_url.to_string()
    }
}

fn full_repo_path(org: &str, repo: &str) -> String {
    let clean_org = org.trim_matches('/');
    let clean_repo = repo.trim_matches('/');
    if clean_org.is_empty() {
        clean_repo.to_string()
    } else {
        format!("{clean_org}/{clean_repo}")
    }
}

impl CodeupPlatform {
    pub fn new(token: String, endpoint: String, timeout: Duration) -> Result<Self> {
        let (git_username, api_token) = split_codeup_token(&token);
        let (api_base, git_host, is_region) = normalize_codeup_endpoint(&endpoint);
        Ok(Self {
            api_token,
            git_username,
            api_base,
            git_host,
            is_region,
            git_base: None,
            timeout,
            client: build_http_client()?,
            retry_delay: Duration::from_secs(2),
            http_urls: Mutex::new(HashMap::new()),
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

    /// Override retry backoff delay (primarily for fast unit tests).
    pub fn with_retry_delay(mut self, retry_delay: Duration) -> Self {
        self.retry_delay = retry_delay;
        self
    }

    fn auth_headers(&self) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        if !self.api_token.is_empty() {
            if let Ok(val) = HeaderValue::from_str(&self.api_token) {
                headers.insert("x-yunxiao-token", val);
            }
        }
        headers
    }

    fn repos_collection_url(&self, org: &str) -> String {
        if self.is_region {
            format!("{}/oapi/v1/codeup/repositories", self.api_base)
        } else {
            let org_id = org.split('/').next().unwrap_or(org);
            format!(
                "{}/oapi/v1/codeup/organizations/{}/repositories",
                self.api_base,
                encode_path_component(org_id)
            )
        }
    }

    fn repo_item_url(&self, org: &str, repo: &str) -> String {
        let encoded_path = encode_path_component(&full_repo_path(org, repo));
        format!("{}/{}", self.repos_collection_url(org), encoded_path)
    }

    fn cache_http_url(&self, org: &str, repo: &str, url: &str) {
        if !url.is_empty() {
            if let Ok(mut guard) = self.http_urls.lock() {
                guard.insert((org.to_string(), repo.to_string()), url.to_string());
            }
        }
    }

    async fn get_repo(&self, org: &str, repo: &str) -> Result<Option<CodeupRepo>> {
        let url = self.repo_item_url(org, repo);
        let resp = self
            .client
            .get(&url)
            .headers(self.auth_headers())
            .timeout(self.timeout)
            .send()
            .await?;
        let status = resp.status().as_u16();
        if status == 404 {
            return Ok(None);
        }
        if status != 200 {
            let text = resp.text().await.unwrap_or_default();
            return Err(MirrorError::Api {
                platform: "Codeup".to_string(),
                status,
                message: format!("unexpected status checking {org}/{repo}: {text}"),
            });
        }
        let raw: serde_json::Value = resp.json().await?;
        let item: CodeupRepo = serde_json::from_value(unwrap_result(raw))?;
        self.cache_http_url(org, repo, &item.http_url_to_repository);
        Ok(Some(item))
    }

    async fn create_repo(&self, org: &str, repo: &str) -> Result<()> {
        let url = self.repos_collection_url(org);
        let target_path = if self.is_region {
            full_repo_path(org, repo)
        } else {
            let mut segs = org.split('/').filter(|s| !s.is_empty());
            let _org_id = segs.next();
            let sub: Vec<&str> = segs.collect();
            if sub.is_empty() {
                repo.to_string()
            } else {
                format!("{}/{}", sub.join("/"), repo)
            }
        };

        let resp = self
            .client
            .post(&url)
            .query(&[("createParentPath", "true")])
            .headers(self.auth_headers())
            .json(&json!({
                "name": repo,
                "path": target_path,
                "visibility": "private",
            }))
            .timeout(self.timeout)
            .send()
            .await?;
        let status = resp.status().as_u16();
        if status == 200 || status == 201 {
            if let Ok(raw) = resp.json::<serde_json::Value>().await {
                if let Ok(created) = serde_json::from_value::<CodeupRepo>(unwrap_result(raw)) {
                    self.cache_http_url(org, repo, &created.http_url_to_repository);
                }
            }
            return Ok(());
        }
        let text = resp.text().await.unwrap_or_default();
        if matches!(status, 409 | 422) || text.contains("already exists") || text.contains("已存在")
        {
            info!("{repo}: already existed on Codeup (race), continuing");
            let _ = self.get_repo(org, repo).await;
            return Ok(());
        }
        Err(MirrorError::Api {
            platform: "Codeup".to_string(),
            status,
            message: format!("failed to create {org}/{repo}: {text}"),
        })
    }
}

#[async_trait]
impl Platform for CodeupPlatform {
    fn name(&self) -> &'static str {
        "codeup"
    }

    async fn list_repos(&self, org: &str) -> Result<Vec<RepoRef>> {
        let mut repos = Vec::new();
        let mut page = 1u32;
        let org_prefix = format!("{}/", org.trim_matches('/'));
        loop {
            let url = self.repos_collection_url(org);
            let resp = self
                .client
                .get(&url)
                .query(&[("page", page.to_string()), ("perPage", "100".to_string())])
                .headers(self.auth_headers())
                .timeout(self.timeout)
                .send()
                .await?;
            let status = resp.status();
            if !status.is_success() {
                let text = resp.text().await.unwrap_or_default();
                return Err(MirrorError::Api {
                    platform: "Codeup".to_string(),
                    status: status.as_u16(),
                    message: text,
                });
            }
            let raw: serde_json::Value = resp.json().await?;
            let items: Vec<CodeupRepo> = serde_json::from_value(unwrap_result(raw))?;
            if items.is_empty() {
                break;
            }
            for item in items {
                let repo_name = if !item.path.is_empty() {
                    item.path
                        .rsplit('/')
                        .next()
                        .unwrap_or(&item.path)
                        .to_string()
                } else {
                    item.name.clone()
                };
                if !org.trim_matches('/').is_empty() && !item.path_with_namespace.is_empty() {
                    let pwn = item.path_with_namespace.trim_start_matches('/');
                    if !pwn.starts_with(&org_prefix) && pwn != repo_name {
                        continue;
                    }
                }
                self.cache_http_url(org, &repo_name, &item.http_url_to_repository);
                repos.push(RepoRef::new(
                    repo_name,
                    item.default_branch.unwrap_or_else(|| "master".to_string()),
                ));
            }
            page += 1;
        }
        Ok(repos)
    }

    async fn default_branch(&self, org: &str, repo: &str) -> Result<Option<String>> {
        match self.get_repo(org, repo).await? {
            Some(info) => Ok(info.default_branch),
            None => Ok(None),
        }
    }

    async fn branch_sha(&self, org: &str, repo: &str, branch: &str) -> Result<Option<String>> {
        let url = format!(
            "{}/branches/{}",
            self.repo_item_url(org, repo),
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
        let raw: serde_json::Value = resp.json().await?;
        let body: CodeupBranch = serde_json::from_value(unwrap_result(raw))?;
        Ok(body.commit.and_then(|c| c.id.or(c.sha)))
    }

    async fn ensure_repo(&self, org: &str, repo: &str) -> Result<()> {
        let existing = retry_async(3, self.retry_delay, || self.get_repo(org, repo)).await?;
        if existing.is_some() {
            return Ok(());
        }
        info!("{repo}: doesn't exist on Codeup, creating");
        self.create_repo(org, repo).await
    }

    fn clone_url(&self, org: &str, repo: &str) -> String {
        if let Some(base) = &self.git_base {
            return format!("{base}/{org}/{repo}.git");
        }
        if let Ok(guard) = self.http_urls.lock() {
            if let Some(cached) = guard.get(&(org.to_string(), repo.to_string())) {
                return inject_https_credentials(cached, &self.git_username, &self.api_token);
            }
        }
        let raw = format!(
            "https://{}/{}.git",
            self.git_host,
            full_repo_path(org, repo)
        );
        inject_https_credentials(&raw, &self.git_username, &self.api_token)
    }

    fn push_url(&self, org: &str, repo: &str) -> String {
        self.clone_url(org, repo)
    }
}
