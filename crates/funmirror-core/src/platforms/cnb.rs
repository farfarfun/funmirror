//! CNB (cnb.cool) OpenAPI platform (Git mirror + Release & presigned asset read/write/delete).

use std::path::Path;
use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
use log::info;
use reqwest::header::{
    HeaderMap, HeaderValue, ACCEPT, AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE,
};
use serde::{Deserialize, Deserializer};
use serde_json::json;
use tokio::io::AsyncWriteExt;
use tokio_util::io::ReaderStream;

use crate::error::{MirrorError, Result};
use crate::platforms::{build_http_client, encode_path_component, Platform};
use crate::retry::retry_async;
use crate::types::{Release, ReleaseAsset, RepoRef};

const DEFAULT_API: &str = "https://api.cnb.cool";
const DEFAULT_GIT_HOST: &str = "cnb.cool";
const CNB_ACCEPT: &str = "application/vnd.cnb.api+json";

/// CNB (`cnb.cool`) hosting platform client (supports reading, writing, and deleting releases).
pub struct CnbPlatform {
    token: String,
    api_base: String,
    git_host: String,
    git_base: Option<String>,
    timeout: Duration,
    client: reqwest::Client,
    retry_delay: Duration,
}

/// Deserialize a JSON `null` (common in Go APIs for nil slices/strings) as `T::default()`.
fn null_to_default<'de, D, T>(deserializer: D) -> std::result::Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Deserialize)]
struct CnbRepo {
    name: String,
    #[serde(default)]
    default_branch: Option<String>,
}

#[derive(Deserialize)]
struct CnbHeadRef {
    #[serde(default, deserialize_with = "null_to_default")]
    name: String,
}

#[derive(Deserialize)]
struct CnbBranchDetail {
    commit: Option<CnbCommit>,
}

#[derive(Deserialize)]
struct CnbCommit {
    sha: Option<String>,
}

#[derive(Deserialize)]
struct CnbRelease {
    id: serde_json::Value,
    #[serde(default, deserialize_with = "null_to_default")]
    tag_name: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default, deserialize_with = "null_to_default")]
    draft: bool,
    #[serde(default, deserialize_with = "null_to_default")]
    prerelease: bool,
    #[serde(default)]
    tag_commitish: Option<String>,
    #[serde(default, deserialize_with = "null_to_default")]
    assets: Vec<CnbAsset>,
}

#[derive(Deserialize)]
struct CnbAsset {
    id: serde_json::Value,
    #[serde(default, deserialize_with = "null_to_default")]
    name: String,
    size: Option<i64>,
    #[serde(default, deserialize_with = "null_to_default")]
    url: String,
    #[serde(default, deserialize_with = "null_to_default")]
    browser_download_url: String,
}

#[derive(Deserialize)]
struct CnbAssetUploadUrl {
    upload_url: String,
    verify_url: String,
}

fn id_to_string(val: &serde_json::Value) -> String {
    match val {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Encode a CNB organization/group slug while preserving nested `/` separators.
fn encode_slug(slug: &str) -> String {
    slug.split('/')
        .filter(|s| !s.is_empty())
        .map(encode_path_component)
        .collect::<Vec<_>>()
        .join("/")
}

fn repo_slug(org: &str, repo: &str) -> String {
    let encoded_org = encode_slug(org);
    let encoded_repo = encode_path_component(repo);
    if encoded_org.is_empty() {
        encoded_repo
    } else {
        format!("{encoded_org}/{encoded_repo}")
    }
}

fn normalize_cnb_host(endpoint: &str) -> (String, String) {
    let trimmed = endpoint.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return (DEFAULT_API.to_string(), DEFAULT_GIT_HOST.to_string());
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
    if let Some(host) = without_scheme.strip_prefix("api.") {
        (format!("{scheme}://{without_scheme}"), host.to_string())
    } else {
        (
            format!("{scheme}://api.{without_scheme}"),
            without_scheme.to_string(),
        )
    }
}

fn append_ttl_zero(url: &str) -> String {
    if url.contains("ttl=") {
        url.to_string()
    } else if url.contains('?') {
        format!("{url}&ttl=0")
    } else {
        format!("{url}?ttl=0")
    }
}

impl CnbPlatform {
    pub fn new(token: String, timeout: Duration) -> Result<Self> {
        Self::with_endpoint(token, "", timeout)
    }

    pub fn with_endpoint(token: String, endpoint: &str, timeout: Duration) -> Result<Self> {
        let (api_base, git_host) = normalize_cnb_host(endpoint);
        Ok(Self {
            token,
            api_base,
            git_host,
            git_base: None,
            timeout,
            client: build_http_client()?,
            retry_delay: Duration::from_secs(2),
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
        headers.insert(ACCEPT, HeaderValue::from_static(CNB_ACCEPT));
        if !self.token.is_empty() {
            if let Ok(val) = HeaderValue::from_str(&format!("Bearer {}", self.token)) {
                headers.insert(AUTHORIZATION, val);
            }
        }
        headers
    }

    fn resolve_url(&self, raw: &str) -> String {
        if raw.starts_with("http://") || raw.starts_with("https://") {
            raw.to_string()
        } else if raw.starts_with('/') {
            format!("{}{}", self.api_base, raw)
        } else {
            format!("{}/{}", self.api_base, raw)
        }
    }

    async fn repo_exists(&self, org: &str, repo: &str) -> Result<bool> {
        let url = format!("{}/{}", self.api_base, repo_slug(org, repo));
        let resp = self
            .client
            .get(&url)
            .headers(self.auth_headers())
            .timeout(self.timeout)
            .send()
            .await?;
        let status = resp.status().as_u16();
        if status == 200 {
            return Ok(true);
        }
        if status == 404 {
            return Ok(false);
        }
        let text = resp.text().await.unwrap_or_default();
        Err(MirrorError::Api {
            platform: "CNB".to_string(),
            status,
            message: format!("unexpected status checking {org}/{repo}: {text}"),
        })
    }

    async fn create_repo(&self, org: &str, repo: &str) -> Result<()> {
        let url = format!("{}/{}/-/repos", self.api_base, encode_slug(org));
        let resp = self
            .client
            .post(&url)
            .headers(self.auth_headers())
            .json(&json!({
                "name": repo,
                "visibility": "public",
            }))
            .timeout(self.timeout)
            .send()
            .await?;
        let status = resp.status().as_u16();
        if status == 200 || status == 201 {
            return Ok(());
        }
        let text = resp.text().await.unwrap_or_default();
        if matches!(status, 409 | 422) || text.contains("already exists") || text.contains("已存在")
        {
            info!("{repo}: already existed on CNB (race), continuing");
            return Ok(());
        }
        Err(MirrorError::Api {
            platform: "CNB".to_string(),
            status,
            message: format!("failed to create {org}/{repo}: {text}"),
        })
    }

    async fn release_by_tag(&self, org: &str, repo: &str, tag: &str) -> Result<Option<String>> {
        let url = format!(
            "{}/{}/-/releases/tags/{}",
            self.api_base,
            repo_slug(org, repo),
            encode_path_component(tag)
        );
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
                platform: "CNB".to_string(),
                status,
                message: format!("unexpected status reading release {tag} of {org}/{repo}: {text}"),
            });
        }
        let body: CnbRelease = resp.json().await?;
        Ok(Some(id_to_string(&body.id)))
    }

    fn convert_asset(&self, asset: CnbAsset) -> ReleaseAsset {
        let raw_url = if !asset.url.is_empty() {
            asset.url
        } else {
            asset.browser_download_url
        };
        let download_url = if raw_url.is_empty() {
            String::new()
        } else {
            self.resolve_url(&raw_url)
        };
        ReleaseAsset {
            name: asset.name,
            size: asset.size.unwrap_or(-1),
            download_url,
            id: id_to_string(&asset.id),
        }
    }
}

#[async_trait]
impl Platform for CnbPlatform {
    fn name(&self) -> &'static str {
        "cnb"
    }

    fn reads_releases(&self) -> bool {
        true
    }

    fn writes_releases(&self) -> bool {
        true
    }

    fn deletes_releases(&self) -> bool {
        true
    }

    async fn list_repos(&self, org: &str) -> Result<Vec<RepoRef>> {
        let mut repos = Vec::new();
        let mut page = 1u32;
        loop {
            let url = format!("{}/{}/-/repos", self.api_base, encode_slug(org));
            let resp = self
                .client
                .get(&url)
                .query(&[
                    ("page", page.to_string()),
                    ("page_size", "100".to_string()),
                    ("descendant", "all".to_string()),
                ])
                .headers(self.auth_headers())
                .timeout(self.timeout)
                .send()
                .await?;
            let status = resp.status();
            if !status.is_success() {
                let text = resp.text().await.unwrap_or_default();
                return Err(MirrorError::Api {
                    platform: "CNB".to_string(),
                    status: status.as_u16(),
                    message: text,
                });
            }
            let items: Vec<CnbRepo> = resp
                .json::<Option<Vec<CnbRepo>>>()
                .await?
                .unwrap_or_default();
            if items.is_empty() {
                break;
            }
            for item in items {
                let branch = match item.default_branch {
                    Some(b) if !b.is_empty() => b,
                    _ => self
                        .default_branch(org, &item.name)
                        .await?
                        .unwrap_or_else(|| "master".to_string()),
                };
                repos.push(RepoRef::new(item.name, branch));
            }
            page += 1;
        }
        Ok(repos)
    }

    async fn default_branch(&self, org: &str, repo: &str) -> Result<Option<String>> {
        let url = format!("{}/{}/-/git/head", self.api_base, repo_slug(org, repo));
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
        let body: CnbHeadRef = resp.json().await?;
        let branch = body
            .name
            .strip_prefix("refs/heads/")
            .unwrap_or(&body.name)
            .to_string();
        if branch.is_empty() {
            Ok(None)
        } else {
            Ok(Some(branch))
        }
    }

    async fn branch_sha(&self, org: &str, repo: &str, branch: &str) -> Result<Option<String>> {
        let url = format!(
            "{}/{}/-/git/branches/{}",
            self.api_base,
            repo_slug(org, repo),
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
        let body: CnbBranchDetail = resp.json().await?;
        Ok(body.commit.and_then(|c| c.sha))
    }

    async fn ensure_repo(&self, org: &str, repo: &str) -> Result<()> {
        let exists = retry_async(3, self.retry_delay, || self.repo_exists(org, repo)).await?;
        if exists {
            return Ok(());
        }
        info!("{repo}: doesn't exist on CNB, creating");
        self.create_repo(org, repo).await
    }

    fn clone_url(&self, org: &str, repo: &str) -> String {
        if let Some(base) = &self.git_base {
            return format!("{base}/{org}/{repo}.git");
        }
        if !self.token.is_empty() {
            format!(
                "https://cnb:{}@{}/{org}/{repo}.git",
                self.token, self.git_host
            )
        } else {
            format!("https://{}/{org}/{repo}.git", self.git_host)
        }
    }

    fn push_url(&self, org: &str, repo: &str) -> String {
        self.clone_url(org, repo)
    }

    async fn list_releases(&self, org: &str, repo: &str) -> Result<Vec<Release>> {
        let mut releases = Vec::new();
        let mut page = 1u32;
        loop {
            let url = format!("{}/{}/-/releases", self.api_base, repo_slug(org, repo));
            let resp = self
                .client
                .get(&url)
                .query(&[("page", page.to_string()), ("page_size", "100".to_string())])
                .headers(self.auth_headers())
                .timeout(self.timeout)
                .send()
                .await?;
            let status = resp.status().as_u16();
            if status == 404 {
                return Ok(Vec::new());
            }
            if !resp.status().is_success() {
                let text = resp.text().await.unwrap_or_default();
                return Err(MirrorError::Api {
                    platform: "CNB".to_string(),
                    status,
                    message: text,
                });
            }
            let items: Vec<CnbRelease> = resp
                .json::<Option<Vec<CnbRelease>>>()
                .await?
                .unwrap_or_default();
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
                    .map(|a| self.convert_asset(a))
                    .collect();
                releases.push(Release {
                    id: id_to_string(&item.id),
                    tag: item.tag_name,
                    name: item.name.unwrap_or_default(),
                    body: item.body.unwrap_or_default(),
                    prerelease: item.prerelease,
                    target_commitish: item.tag_commitish.unwrap_or_default(),
                    assets,
                });
            }
            page += 1;
        }
        Ok(releases)
    }

    async fn download_asset(&self, asset: &ReleaseAsset, dest_path: &Path) -> Result<()> {
        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT, HeaderValue::from_static("application/octet-stream"));
        if !self.token.is_empty() {
            if let Ok(val) = HeaderValue::from_str(&format!("Bearer {}", self.token)) {
                headers.insert(AUTHORIZATION, val);
            }
        }
        let download_timeout = self.timeout.max(Duration::from_secs(300));
        let url = self.resolve_url(&asset.download_url);
        let resp = self
            .client
            .get(&url)
            .headers(headers)
            .timeout(download_timeout)
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(MirrorError::Api {
                platform: "CNB".to_string(),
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

        let url = format!("{}/{}/-/releases", self.api_base, repo_slug(org, repo));
        let name = if release.name.is_empty() {
            release.tag.as_str()
        } else {
            release.name.as_str()
        };
        let mut payload = json!({
            "tag_name": release.tag,
            "name": name,
            "body": release.body,
            "draft": false,
            "prerelease": release.prerelease,
        });
        if !release.target_commitish.is_empty() {
            payload["target_commitish"] = json!(release.target_commitish);
        }

        let resp = self
            .client
            .post(&url)
            .headers(self.auth_headers())
            .json(&payload)
            .timeout(self.timeout)
            .send()
            .await?;
        let status = resp.status().as_u16();
        if status == 200 || status == 201 {
            let created: CnbRelease = resp.json().await?;
            return Ok((id_to_string(&created.id), true));
        }
        let text = resp.text().await.unwrap_or_default();
        if matches!(status, 400 | 409 | 422) {
            if let Some(id) = self.release_by_tag(org, repo, &release.tag).await? {
                return Ok((id, false));
            }
        }
        Err(MirrorError::Api {
            platform: "CNB".to_string(),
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
            "{}/{}/-/releases/{}",
            self.api_base,
            repo_slug(org, repo),
            encode_path_component(release_id)
        );
        let resp = self
            .client
            .get(&url)
            .headers(self.auth_headers())
            .timeout(self.timeout)
            .send()
            .await?;
        let status = resp.status().as_u16();
        if status == 404 {
            return Ok(Vec::new());
        }
        if !resp.status().is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(MirrorError::Api {
                platform: "CNB".to_string(),
                status,
                message: text,
            });
        }
        let release: CnbRelease = resp.json().await?;
        Ok(release
            .assets
            .into_iter()
            .map(|a| self.convert_asset(a))
            .collect())
    }

    async fn upload_asset(
        &self,
        org: &str,
        repo: &str,
        release_id: &str,
        path: &Path,
    ) -> Result<()> {
        let filename = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("asset")
            .to_string();
        let len = tokio::fs::metadata(path).await?.len();

        // Step 1: Request presigned upload_url and verify_url.
        let req_url = format!(
            "{}/{}/-/releases/{}/asset-upload-url",
            self.api_base,
            repo_slug(org, repo),
            encode_path_component(release_id)
        );
        let resp = self
            .client
            .post(&req_url)
            .headers(self.auth_headers())
            .json(&json!({
                "asset_name": filename,
                "size": len,
                "overwrite": true,
                "ttl": 0,
            }))
            .timeout(self.timeout)
            .send()
            .await?;
        let status = resp.status().as_u16();
        if status != 200 && status != 201 {
            let text = resp.text().await.unwrap_or_default();
            return Err(MirrorError::Api {
                platform: "CNB".to_string(),
                status,
                message: format!(
                    "failed to request upload url for {filename} on release {release_id} of {org}/{repo}: {text}"
                ),
            });
        }
        let upload_info: CnbAssetUploadUrl = resp.json().await?;
        let upload_url = self.resolve_url(&upload_info.upload_url);
        let verify_url = append_ttl_zero(&self.resolve_url(&upload_info.verify_url));

        // Step 2: Stream file body directly to presigned object-storage URL WITHOUT Authorization header.
        let upload_timeout = self.timeout.max(Duration::from_secs(600));
        retry_async(3, self.retry_delay, || async {
            let file = tokio::fs::File::open(path).await?;
            let stream = ReaderStream::new(file);
            let body = reqwest::Body::wrap_stream(stream);
            let put_resp = self
                .client
                .put(&upload_url)
                .header(CONTENT_TYPE, "application/octet-stream")
                .header(CONTENT_LENGTH, len)
                .body(body)
                .timeout(upload_timeout)
                .send()
                .await?;
            let put_status = put_resp.status().as_u16();
            if matches!(put_status, 200 | 201 | 204) {
                return Ok(());
            }
            let text = put_resp.text().await.unwrap_or_default();
            Err(MirrorError::Api {
                platform: "CNB".to_string(),
                status: put_status,
                message: format!(
                    "failed presigned PUT for {filename} on release {release_id} of {org}/{repo}: {text}"
                ),
            })
        })
        .await?;

        // Step 3: Confirm upload with Bearer token so the asset is committed permanently (ttl=0).
        retry_async(3, self.retry_delay, || async {
            let verify_resp = self
                .client
                .post(&verify_url)
                .headers(self.auth_headers())
                .timeout(self.timeout)
                .send()
                .await?;
            let v_status = verify_resp.status().as_u16();
            if matches!(v_status, 200 | 201 | 204) {
                return Ok(());
            }
            let text = verify_resp.text().await.unwrap_or_default();
            Err(MirrorError::Api {
                platform: "CNB".to_string(),
                status: v_status,
                message: format!(
                    "failed to verify upload for {filename} on release {release_id} of {org}/{repo}: {text}"
                ),
            })
        })
        .await
    }

    async fn delete_asset(
        &self,
        org: &str,
        repo: &str,
        release_id: &str,
        asset: &ReleaseAsset,
    ) -> Result<()> {
        let url = format!(
            "{}/{}/-/releases/{}/assets/{}",
            self.api_base,
            repo_slug(org, repo),
            encode_path_component(release_id),
            encode_path_component(&asset.id)
        );
        let resp = self
            .client
            .delete(&url)
            .headers(self.auth_headers())
            .timeout(self.timeout)
            .send()
            .await?;
        let status = resp.status().as_u16();
        if matches!(status, 200 | 204 | 404) {
            return Ok(());
        }
        let text = resp.text().await.unwrap_or_default();
        Err(MirrorError::Api {
            platform: "CNB".to_string(),
            status,
            message: format!(
                "failed to delete attachment {} from release {release_id} of {org}/{repo}: {text}",
                asset.name
            ),
        })
    }

    async fn delete_release(&self, org: &str, repo: &str, release_id: &str) -> Result<()> {
        let url = format!(
            "{}/{}/-/releases/{}",
            self.api_base,
            repo_slug(org, repo),
            encode_path_component(release_id)
        );
        let resp = self
            .client
            .delete(&url)
            .headers(self.auth_headers())
            .timeout(self.timeout)
            .send()
            .await?;
        let status = resp.status().as_u16();
        if matches!(status, 200 | 204 | 404) {
            return Ok(());
        }
        let text = resp.text().await.unwrap_or_default();
        Err(MirrorError::Api {
            platform: "CNB".to_string(),
            status,
            message: format!("failed to delete release {release_id} of {org}/{repo}: {text}"),
        })
    }
}
