//! Offline integration & unit tests for `funmirror-core`.
//!
//! Uses a local `tokio::net::TcpListener` HTTP mock server and real local bare
//! `git` repositories so every test runs fast and completely offline.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use funmirror_core::{
    append_github_output, append_github_step_summary, detect_repo, sync_org, sync_releases,
    sync_releases_with_prune, sync_repo, CnbPlatform, CodeupPlatform, DetectOutcome,
    GitCodePlatform, GitHubPlatform, GitLabPlatform, GiteePlatform, MirrorError, OrgSyncOptions,
    Platform, Release, ReleaseAsset, RepoRef, Result, StateEntry, SyncContext, SyncStatus,
};
use tempfile::tempdir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

// ---------------------------------------------------------------------------
// Minimal local HTTP mock server
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct RecordedReq {
    method: String,
    target: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

#[derive(Debug, Clone)]
struct MockResp {
    status: u16,
    content_type: String,
    body: Vec<u8>,
}

impl MockResp {
    fn json(status: u16, body: &str) -> Self {
        Self {
            status,
            content_type: "application/json".to_string(),
            body: body.as_bytes().to_vec(),
        }
    }

    fn text(status: u16, body: &str) -> Self {
        Self {
            status,
            content_type: "text/plain".to_string(),
            body: body.as_bytes().to_vec(),
        }
    }

    fn bytes(status: u16, body: Vec<u8>) -> Self {
        Self {
            status,
            content_type: "application/octet-stream".to_string(),
            body,
        }
    }
}

async fn read_http_request(stream: &mut tokio::net::TcpStream) -> Option<RecordedReq> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
    };

    let head = String::from_utf8_lossy(&buf[..header_end]);
    let mut lines = head.lines();
    let first = lines.next()?;
    let mut parts = first.split_whitespace();
    let method = parts.next()?.to_string();
    let target = parts.next()?.to_string();

    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    let content_length: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);

    let mut body = buf[header_end + 4..].to_vec();
    while body.len() < content_length {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(content_length);

    Some(RecordedReq {
        method,
        target,
        headers,
        body,
    })
}

async fn spawn_mock_server<F>(handler: F) -> (String, Arc<Mutex<Vec<RecordedReq>>>)
where
    F: Fn(&RecordedReq) -> MockResp + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let recorded_clone = Arc::clone(&recorded);
    let handler = Arc::new(handler);

    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let recorded = Arc::clone(&recorded_clone);
            let handler = Arc::clone(&handler);
            tokio::spawn(async move {
                if let Some(req) = read_http_request(&mut stream).await {
                    let resp = handler(&req);
                    recorded.lock().unwrap().push(req);
                    let header = format!(
                        "HTTP/1.1 {} OK\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        resp.status,
                        resp.content_type,
                        resp.body.len()
                    );
                    let _ = stream.write_all(header.as_bytes()).await;
                    let _ = stream.write_all(&resp.body).await;
                    let _ = stream.flush().await;
                }
            });
        }
    });

    (format!("http://{addr}"), recorded)
}

// ---------------------------------------------------------------------------
// Local git repo helpers
// ---------------------------------------------------------------------------

fn run_git_sync(args: &[&str], cwd: Option<&Path>) -> String {
    let mut cmd = Command::new("git");
    cmd.args(args);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    cmd.env("GIT_AUTHOR_NAME", "Test User")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test User")
        .env("GIT_COMMITTER_EMAIL", "test@example.com");
    let out = cmd.output().expect("git command");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Create a bare git repository with one commit on `branch` and an optional tag, returning the head SHA.
fn create_bare_repo_with_commit(
    base: &Path,
    org: &str,
    repo: &str,
    branch: &str,
    tag: Option<&str>,
) -> String {
    let bare = base.join(org).join(format!("{repo}.git"));
    std::fs::create_dir_all(&bare).unwrap();
    run_git_sync(&["init", "--bare", "--initial-branch", branch], Some(&bare));

    let work = tempdir().unwrap();
    run_git_sync(&["init", "--initial-branch", branch], Some(work.path()));
    std::fs::write(work.path().join("README.md"), format!("# {repo}\n")).unwrap();
    run_git_sync(&["add", "."], Some(work.path()));
    run_git_sync(&["commit", "-m", "initial"], Some(work.path()));
    if let Some(t) = tag {
        run_git_sync(&["tag", t], Some(work.path()));
    }
    let sha = run_git_sync(&["rev-parse", "HEAD"], Some(work.path()));
    run_git_sync(
        &["remote", "add", "origin", bare.to_str().unwrap()],
        Some(work.path()),
    );
    run_git_sync(&["push", "origin", branch], Some(work.path()));
    if let Some(t) = tag {
        run_git_sync(&["push", "origin", t], Some(work.path()));
    }
    sha
}

fn create_empty_bare_repo(base: &Path, org: &str, repo: &str) {
    let bare = base.join(org).join(format!("{repo}.git"));
    std::fs::create_dir_all(&bare).unwrap();
    run_git_sync(&["init", "--bare"], Some(&bare));
}

// ---------------------------------------------------------------------------
// Platform HTTP mock tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn github_platform_repos_branches_ensure_and_releases() {
    let download_url_holder = Arc::new(Mutex::new(String::new()));
    let dl_clone = Arc::clone(&download_url_holder);

    let (base, recorded) = spawn_mock_server(move |req| match (req.method.as_str(), req.target.as_str()) {
        ("GET", "/orgs/myorg/repos?type=all&per_page=100&page=1") => MockResp::json(
            200,
            r#"[{"name":"r1","default_branch":"main"},{"name":"r2","default_branch":"master"}]"#,
        ),
        ("GET", "/orgs/myorg/repos?type=all&per_page=100&page=2") => MockResp::json(200, "[]"),
        ("GET", "/repos/myorg/r1") => MockResp::json(200, r#"{"name":"r1","default_branch":"main"}"#),
        ("GET", "/repos/myorg/missing") => MockResp::json(404, r#"{"message":"Not Found"}"#),
        ("POST", "/orgs/myorg/repos") => MockResp::json(201, r#"{"name":"missing"}"#),
        ("GET", "/repos/myorg/r1/branches/main") => {
            MockResp::json(200, r#"{"commit":{"sha":"sha-r1"}}"#)
        }
        ("GET", "/repos/myorg/r1/releases?per_page=100&page=1") => {
            let dl = dl_clone.lock().unwrap().clone();
            let body = format!(
                r#"[
                    {{"tag_name":"v2-draft","draft":true,"assets":[]}},
                    {{"tag_name":"v1","name":"Release 1","body":"notes","draft":false,"prerelease":false,"target_commitish":"main","assets":[{{"name":"app.bin","size":7,"url":"{dl}"}}]}}
                ]"#
            );
            MockResp::json(200, &body)
        }
        ("GET", "/repos/myorg/r1/releases?per_page=100&page=2") => MockResp::json(200, "[]"),
        ("GET", "/repos/myorg/no-rel/releases?per_page=100&page=1") => MockResp::json(404, "{}"),
        ("GET", "/asset/1") => MockResp::bytes(200, b"payload".to_vec()),
        _ => MockResp::text(404, "unexpected"),
    })
    .await;

    *download_url_holder.lock().unwrap() = format!("{base}/asset/1");

    let gh = GitHubPlatform::new("gh-tok".to_string(), Duration::from_secs(5))
        .unwrap()
        .with_api_base(&base);

    assert_eq!(gh.name(), "github");
    assert!(gh.reads_releases());
    assert!(!gh.writes_releases());
    assert_eq!(
        gh.clone_url("myorg", "r1"),
        "https://x-access-token:gh-tok@github.com/myorg/r1.git"
    );

    let repos = gh.list_repos("myorg").await.unwrap();
    assert_eq!(repos.len(), 2);
    assert_eq!(repos[0], RepoRef::new("r1", "main"));
    assert_eq!(
        gh.default_branch("myorg", "r1").await.unwrap().as_deref(),
        Some("main")
    );
    assert_eq!(
        gh.branch_sha("myorg", "r1", "main")
            .await
            .unwrap()
            .as_deref(),
        Some("sha-r1")
    );

    gh.ensure_repo("myorg", "r1").await.unwrap();
    gh.ensure_repo("myorg", "missing").await.unwrap();

    // Releases: draft skipped, 404 -> empty
    let rels = gh.list_releases("myorg", "r1").await.unwrap();
    assert_eq!(rels.len(), 1);
    assert_eq!(rels[0].tag, "v1");
    assert_eq!(rels[0].assets.len(), 1);
    assert!(gh
        .list_releases("myorg", "no-rel")
        .await
        .unwrap()
        .is_empty());

    let dir = tempdir().unwrap();
    let dst = dir.path().join("app.bin");
    gh.download_asset(&rels[0].assets[0], &dst).await.unwrap();
    assert_eq!(std::fs::read(&dst).unwrap(), b"payload");

    let reqs = recorded.lock().unwrap();
    let asset_req = reqs.iter().find(|r| r.target == "/asset/1").unwrap();
    assert_eq!(
        asset_req.headers.get("accept").map(String::as_str),
        Some("application/octet-stream")
    );
    assert_eq!(
        asset_req.headers.get("authorization").map(String::as_str),
        Some("token gh-tok")
    );
}

#[tokio::test]
async fn gitee_platform_ensure_releases_throttle_and_ls_remote() {
    let create_attempts = Arc::new(Mutex::new(0usize));
    let create_attempts_clone = Arc::clone(&create_attempts);

    let (base, recorded) =
        spawn_mock_server(
            move |req| match (req.method.as_str(), req.target.as_str()) {
                ("GET", "/repos/org/exists?access_token=tok") => MockResp::json(200, "{}"),
                ("GET", "/repos/org/missing?access_token=tok") => MockResp::json(404, "{}"),
                ("GET", "/repos/org/race?access_token=tok") => MockResp::json(404, "{}"),
                ("POST", "/orgs/org/repos") => {
                    let body = String::from_utf8_lossy(&req.body);
                    if body.contains("name=race") {
                        MockResp::text(422, "已存在同地址仓库（忽略大小写）")
                    } else {
                        MockResp::json(201, "{}")
                    }
                }
                ("GET", "/repos/org/repo1/releases/tags/v1?access_token=tok") => {
                    MockResp::json(200, r#"{"id":9}"#)
                }
                ("GET", "/repos/org/repo1/releases/tags/v2?access_token=tok") => {
                    MockResp::json(404, "{}")
                }
                ("GET", "/repos/org/repo1/releases/tags/v-race?access_token=tok") => {
                    let mut n = create_attempts_clone.lock().unwrap();
                    *n += 1;
                    if *n == 1 {
                        MockResp::json(404, "{}")
                    } else {
                        MockResp::json(200, r#"{"id":13}"#)
                    }
                }
                ("POST", "/repos/org/repo1/releases") => {
                    let body = String::from_utf8_lossy(&req.body);
                    if body.contains("tag_name=v-race") {
                        MockResp::text(400, "发行版的标签已存在")
                    } else {
                        MockResp::json(201, r#"{"id":11}"#)
                    }
                }
                (
                    "GET",
                    "/repos/org/repo1/releases/9/attach_files?access_token=tok&per_page=100",
                ) => MockResp::json(200, r#"[{"id":7,"name":"a.tar.gz","size":10}]"#),
                ("POST", "/repos/org/repo1/releases/9/attach_files") => MockResp::json(201, "{}"),
                ("DELETE", "/repos/org/repo1/releases/9/attach_files/7?access_token=tok") => {
                    MockResp::text(204, "")
                }
                _ => MockResp::text(404, "unexpected"),
            },
        )
        .await;

    let gitee = GiteePlatform::new(
        "tok".to_string(),
        "/tmp/mykey".to_string(),
        Duration::from_secs(5),
    )
    .unwrap()
    .with_api_base(&base)
    .with_min_interval(Duration::from_millis(30))
    .with_delays(Duration::from_millis(1), Duration::from_millis(1));

    assert!(gitee.writes_releases());
    assert!(!gitee.reads_releases());
    let env = gitee.git_env();
    assert!(env["GIT_SSH_COMMAND"].contains("/tmp/mykey"));
    assert!(env["GIT_SSH_COMMAND"].contains("BatchMode=yes"));

    let gitee_no_key =
        GiteePlatform::new("tok".to_string(), String::new(), Duration::from_secs(5)).unwrap();
    assert!(gitee_no_key.git_env().is_empty());

    // Throttle check: two consecutive calls take at least min_interval.
    let start = Instant::now();
    gitee.ensure_repo("org", "exists").await.unwrap();
    gitee.ensure_repo("org", "missing").await.unwrap();
    assert!(start.elapsed() >= Duration::from_millis(25));

    // Race on create repo succeeds.
    gitee.ensure_repo("org", "race").await.unwrap();

    // Release lookup, create with non-empty fallback body, and create race.
    assert_eq!(
        gitee
            .ensure_release("org", "repo1", &Release::new("v1"))
            .await
            .unwrap(),
        ("9".to_string(), false)
    );
    assert_eq!(
        gitee
            .ensure_release("org", "repo1", &Release::new("v2"))
            .await
            .unwrap(),
        ("11".to_string(), true)
    );
    assert_eq!(
        gitee
            .ensure_release("org", "repo1", &Release::new("v-race"))
            .await
            .unwrap(),
        ("13".to_string(), false)
    );

    let assets = gitee.release_assets("org", "repo1", "9").await.unwrap();
    assert_eq!(assets.len(), 1);
    assert_eq!(
        (
            assets[0].name.as_str(),
            assets[0].size,
            assets[0].id.as_str()
        ),
        ("a.tar.gz", 10, "7")
    );

    let dir = tempdir().unwrap();
    let file = dir.path().join("upload.bin");
    std::fs::write(&file, b"hello-gitee").unwrap();
    gitee
        .upload_asset("org", "repo1", "9", &file)
        .await
        .unwrap();
    gitee
        .delete_asset("org", "repo1", "9", &assets[0])
        .await
        .unwrap();

    // Verify non-empty body was posted for v2 and multipart upload contained filename + payload.
    {
        let reqs = recorded.lock().unwrap();
        let create_v2 = reqs
            .iter()
            .find(|r| {
                r.method == "POST"
                    && r.target.ends_with("/releases")
                    && String::from_utf8_lossy(&r.body).contains("tag_name=v2")
            })
            .unwrap();
        let form = String::from_utf8_lossy(&create_v2.body);
        assert!(
            form.contains("body=v2"),
            "expected non-empty body=v2, got: {form}"
        );

        let upload = reqs
            .iter()
            .find(|r| r.method == "POST" && r.target.ends_with("/attach_files"))
            .unwrap();
        let mp = String::from_utf8_lossy(&upload.body);
        assert!(mp.contains("upload.bin"));
        assert!(mp.contains("hello-gitee"));
    }

    // Verify branch_sha uses git ls-remote against a real local bare repo (zero REST calls!).
    let git_dir = tempdir().unwrap();
    let expected_sha = create_bare_repo_with_commit(git_dir.path(), "org", "r1", "main", None);
    let gitee_git = GiteePlatform::new("tok".to_string(), String::new(), Duration::from_secs(5))
        .unwrap()
        .with_api_base(&base)
        .with_git_base(git_dir.path().to_str().unwrap());

    let count_before = recorded.lock().unwrap().len();
    let sha = gitee_git.branch_sha("org", "r1", "main").await.unwrap();
    assert_eq!(sha.as_deref(), Some(expected_sha.as_str()));
    assert_eq!(
        gitee_git
            .branch_sha("org", "r1", "nonexistent")
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        gitee_git
            .branch_sha("org", "missing-repo", "main")
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        recorded.lock().unwrap().len(),
        count_before,
        "branch_sha must not hit REST API"
    );
}

#[tokio::test]
async fn gitlab_and_gitcode_platforms() {
    let (base, recorded) =
        spawn_mock_server(
            move |req| match (req.method.as_str(), req.target.as_str()) {
                // GitLab
                ("GET", "/api/v4/projects/grp%2Fexists") => {
                    MockResp::json(200, r#"{"default_branch":"main"}"#)
                }
                ("GET", "/api/v4/projects/grp%2Fmissing") => MockResp::json(404, "{}"),
                ("GET", "/api/v4/projects/grp%2Frace") => MockResp::json(404, "{}"),
                ("GET", "/api/v4/groups/grp") => MockResp::json(200, r#"{"id":42}"#),
                ("POST", "/api/v4/projects") => {
                    let body = String::from_utf8_lossy(&req.body);
                    if body.contains(r#""name":"race""#) {
                        MockResp::text(400, r#"{"message":{"path":["has already been taken"]}}"#)
                    } else {
                        MockResp::json(201, "{}")
                    }
                }
                ("GET", "/api/v4/projects/grp%2Fexists/repository/branches/main") => {
                    MockResp::json(200, r#"{"commit":{"id":"gl-sha"}}"#)
                }
                // GitCode
                ("GET", "/api/v5/repos/org/exists") => {
                    MockResp::json(200, r#"{"default_branch":"main"}"#)
                }
                ("GET", "/api/v5/repos/org/missing") => MockResp::json(404, "{}"),
                ("GET", "/api/v5/repos/org/race") => MockResp::json(404, "{}"),
                ("POST", "/api/v5/orgs/org/repos") => {
                    let body = String::from_utf8_lossy(&req.body);
                    if body.contains(r#""name":"race""#) {
                        MockResp::text(422, "repo already exists")
                    } else {
                        MockResp::json(201, "{}")
                    }
                }
                ("GET", "/api/v5/repos/org/exists/branches/main") => {
                    MockResp::json(200, r#"{"commit":{"id":"gc-sha"}}"#)
                }
                ("GET", "/api/v5/repos/org/exists/branches/missing") => MockResp::json(404, "{}"),
                _ => MockResp::text(404, "unexpected"),
            },
        )
        .await;

    // GitLab self-hosted host formatting
    let gl_host = GitLabPlatform::new(
        "tok".to_string(),
        "gitlab.example.com".to_string(),
        Duration::from_secs(5),
    )
    .unwrap();
    assert_eq!(gl_host.api_base(), "https://gitlab.example.com/api/v4");
    assert_eq!(
        gl_host.clone_url("group", "repo1"),
        "https://oauth2:tok@gitlab.example.com/group/repo1.git"
    );

    let gl =
        GitLabPlatform::new("gl-tok".to_string(), base.clone(), Duration::from_secs(5)).unwrap();
    gl.ensure_repo("grp", "exists").await.unwrap();
    gl.ensure_repo("grp", "missing").await.unwrap();
    gl.ensure_repo("grp", "race").await.unwrap();
    assert_eq!(
        gl.branch_sha("grp", "exists", "main")
            .await
            .unwrap()
            .as_deref(),
        Some("gl-sha")
    );

    // GitCode
    let gc = GitCodePlatform::new("gc-tok".to_string(), Duration::from_secs(5))
        .unwrap()
        .with_api_base(format!("{base}/api/v5"));
    assert_eq!(
        gc.clone_url("org", "repo1"),
        "https://oauth2:gc-tok@gitcode.com/org/repo1.git"
    );
    gc.ensure_repo("org", "exists").await.unwrap();
    gc.ensure_repo("org", "missing").await.unwrap();
    gc.ensure_repo("org", "race").await.unwrap();
    assert_eq!(
        gc.branch_sha("org", "exists", "main")
            .await
            .unwrap()
            .as_deref(),
        Some("gc-sha")
    );
    assert_eq!(
        gc.branch_sha("org", "exists", "missing").await.unwrap(),
        None
    );

    let reqs = recorded.lock().unwrap();
    assert!(reqs
        .iter()
        .any(|r| r.headers.get("private-token").map(String::as_str) == Some("gl-tok")));
    assert!(reqs
        .iter()
        .any(|r| r.headers.get("authorization").map(String::as_str) == Some("Bearer gc-tok")));
}

// ---------------------------------------------------------------------------
// Mock Platform for sync_releases / detect_repo / sync_repo / sync_org tests
// ---------------------------------------------------------------------------

#[derive(Default)]
struct FakeState {
    repos: Vec<RepoRef>,
    default_branches: HashMap<String, String>,
    shas: HashMap<(String, String), Option<String>>,
    fail_branch_sha: bool,
    fail_ensure_repo: HashMap<String, String>,
    releases: Vec<Release>,
    release_created: bool,
    existing_assets: Vec<ReleaseAsset>,
    fail_releases: bool,
    // Call logs
    list_repos_calls: usize,
    default_branch_calls: Vec<String>,
    branch_sha_calls: Vec<(String, String)>,
    ensure_repo_calls: Vec<String>,
    ensure_release_tags: Vec<String>,
    release_assets_calls: usize,
    downloaded: Vec<String>,
    uploaded: Vec<(String, PathBuf)>,
    deleted: Vec<String>,
    git_base: Option<PathBuf>,
}

struct FakePlatform {
    platform_name: &'static str,
    can_read_rel: bool,
    can_write_rel: bool,
    state: Mutex<FakeState>,
}

impl FakePlatform {
    fn new(name: &'static str) -> Arc<Self> {
        Arc::new(Self {
            platform_name: name,
            can_read_rel: false,
            can_write_rel: false,
            state: Mutex::new(FakeState::default()),
        })
    }

    fn with_releases(name: &'static str, read: bool, write: bool) -> Arc<Self> {
        Arc::new(Self {
            platform_name: name,
            can_read_rel: read,
            can_write_rel: write,
            state: Mutex::new(FakeState::default()),
        })
    }
}

#[async_trait]
impl Platform for FakePlatform {
    fn name(&self) -> &'static str {
        self.platform_name
    }

    fn reads_releases(&self) -> bool {
        self.can_read_rel
    }

    fn writes_releases(&self) -> bool {
        self.can_write_rel
    }

    async fn list_repos(&self, _org: &str) -> Result<Vec<RepoRef>> {
        let mut s = self.state.lock().unwrap();
        s.list_repos_calls += 1;
        Ok(s.repos.clone())
    }

    async fn default_branch(&self, _org: &str, repo: &str) -> Result<Option<String>> {
        let mut s = self.state.lock().unwrap();
        s.default_branch_calls.push(repo.to_string());
        Ok(s.default_branches.get(repo).cloned())
    }

    async fn branch_sha(&self, _org: &str, repo: &str, branch: &str) -> Result<Option<String>> {
        let mut s = self.state.lock().unwrap();
        s.branch_sha_calls
            .push((repo.to_string(), branch.to_string()));
        if s.fail_branch_sha {
            return Err(MirrorError::Other("boom".to_string()));
        }
        Ok(s.shas
            .get(&(repo.to_string(), branch.to_string()))
            .cloned()
            .flatten())
    }

    async fn ensure_repo(&self, org: &str, repo: &str) -> Result<()> {
        let mut s = self.state.lock().unwrap();
        s.ensure_repo_calls.push(repo.to_string());
        if let Some(msg) = s.fail_ensure_repo.get(repo) {
            return Err(MirrorError::Other(msg.clone()));
        }
        if let Some(base) = &s.git_base {
            let bare = base.join(org).join(format!("{repo}.git"));
            if !bare.exists() {
                std::fs::create_dir_all(&bare)?;
                run_git_sync(&["init", "--bare"], Some(&bare));
            }
        }
        Ok(())
    }

    fn clone_url(&self, org: &str, repo: &str) -> String {
        let s = self.state.lock().unwrap();
        if let Some(base) = &s.git_base {
            return base
                .join(org)
                .join(format!("{repo}.git"))
                .to_string_lossy()
                .into_owned();
        }
        format!("file:///nonexistent/{org}/{repo}.git")
    }

    fn push_url(&self, org: &str, repo: &str) -> String {
        self.clone_url(org, repo)
    }

    async fn list_releases(&self, _org: &str, _repo: &str) -> Result<Vec<Release>> {
        let s = self.state.lock().unwrap();
        if s.fail_releases {
            return Err(MirrorError::Other("release boom".to_string()));
        }
        Ok(s.releases.clone())
    }

    async fn download_asset(&self, asset: &ReleaseAsset, dest_path: &Path) -> Result<()> {
        self.state
            .lock()
            .unwrap()
            .downloaded
            .push(asset.name.clone());
        std::fs::write(dest_path, b"x")?;
        Ok(())
    }

    async fn ensure_release(
        &self,
        _org: &str,
        _repo: &str,
        release: &Release,
    ) -> Result<(String, bool)> {
        let mut s = self.state.lock().unwrap();
        if s.fail_releases {
            return Err(MirrorError::Other("release boom".to_string()));
        }
        s.ensure_release_tags.push(release.tag.clone());
        Ok(("42".to_string(), s.release_created))
    }

    async fn release_assets(
        &self,
        _org: &str,
        _repo: &str,
        _release_id: &str,
    ) -> Result<Vec<ReleaseAsset>> {
        let mut s = self.state.lock().unwrap();
        s.release_assets_calls += 1;
        Ok(s.existing_assets.clone())
    }

    async fn upload_asset(
        &self,
        _org: &str,
        _repo: &str,
        _release_id: &str,
        path: &Path,
    ) -> Result<()> {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        self.state
            .lock()
            .unwrap()
            .uploaded
            .push((name, path.to_path_buf()));
        Ok(())
    }

    async fn delete_asset(
        &self,
        _org: &str,
        _repo: &str,
        _release_id: &str,
        asset: &ReleaseAsset,
    ) -> Result<()> {
        self.state.lock().unwrap().deleted.push(asset.id.clone());
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Release sync tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn release_sync_covers_all_diff_limit_order_and_cleanup_cases() {
    // 1. No releases -> noop
    let src = FakePlatform::with_releases("github", true, false);
    let dst = FakePlatform::with_releases("gitee", false, true);
    let s = sync_releases("r1", "s", "d", src.as_ref(), dst.as_ref(), 0, None)
        .await
        .unwrap();
    assert!(!s.changed());
    assert!(dst.state.lock().unwrap().ensure_release_tags.is_empty());

    // 2. Creates release & uploads assets without listing existing assets
    let src = FakePlatform::with_releases("github", true, false);
    let dst = FakePlatform::with_releases("gitee", false, true);
    {
        let mut r = Release::new("v1");
        r.assets = vec![
            ReleaseAsset::new("a.tar.gz", 10),
            ReleaseAsset::new("b.deb", 20),
        ];
        src.state.lock().unwrap().releases = vec![r];
        dst.state.lock().unwrap().release_created = true;
    }
    let dir = tempdir().unwrap();
    let s = sync_releases(
        "r1",
        "s",
        "d",
        src.as_ref(),
        dst.as_ref(),
        0,
        Some(dir.path()),
    )
    .await
    .unwrap();
    assert_eq!(s.releases_created, 1);
    assert_eq!(s.assets_uploaded, 2);
    assert_eq!(dst.state.lock().unwrap().release_assets_calls, 0);
    // Peak disk cleanup: staged files must be deleted after upload.
    for (_, staged_path) in &dst.state.lock().unwrap().uploaded {
        assert!(!staged_path.exists());
    }

    // 3. Same size skipped, unknown size (-1) skipped, changed size deletes stale first
    let src = FakePlatform::with_releases("github", true, false);
    let dst = FakePlatform::with_releases("gitee", false, true);
    {
        let mut r = Release::new("v1");
        r.assets = vec![
            ReleaseAsset::new("same.bin", 10),
            ReleaseAsset::new("unknown.bin", -1),
            ReleaseAsset::new("changed.bin", 99),
        ];
        src.state.lock().unwrap().releases = vec![r];
        dst.state.lock().unwrap().release_created = false;
        dst.state.lock().unwrap().existing_assets = vec![
            ReleaseAsset {
                name: "same.bin".into(),
                size: 10,
                download_url: String::new(),
                id: "1".into(),
            },
            ReleaseAsset {
                name: "unknown.bin".into(),
                size: 10,
                download_url: String::new(),
                id: "2".into(),
            },
            ReleaseAsset {
                name: "changed.bin".into(),
                size: 10,
                download_url: String::new(),
                id: "7".into(),
            },
        ];
    }
    let s = sync_releases("r1", "s", "d", src.as_ref(), dst.as_ref(), 0, None)
        .await
        .unwrap();
    assert_eq!(s.releases_created, 0);
    assert_eq!(s.assets_uploaded, 1);
    assert_eq!(dst.state.lock().unwrap().deleted, vec!["7"]);

    // 4. Clean pass still reports releases_checked
    let src = FakePlatform::with_releases("github", true, false);
    let dst = FakePlatform::with_releases("gitee", false, true);
    src.state.lock().unwrap().releases = vec![Release::new("v2"), Release::new("v1")];
    dst.state.lock().unwrap().release_created = false;
    let s = sync_releases("r1", "s", "d", src.as_ref(), dst.as_ref(), 0, None)
        .await
        .unwrap();
    assert!(!s.changed());
    assert_eq!(s.releases_checked, 2);
    assert_eq!(s.describe(), "2 release(s) already there");

    // 5. Limit keeps most recent and uploads oldest first
    let src = FakePlatform::with_releases("github", true, false);
    let dst = FakePlatform::with_releases("gitee", false, true);
    src.state.lock().unwrap().releases = (0..5).map(|i| Release::new(format!("v{i}"))).collect();
    dst.state.lock().unwrap().release_created = true;
    sync_releases("r1", "s", "d", src.as_ref(), dst.as_ref(), 2, None)
        .await
        .unwrap();
    assert_eq!(
        dst.state.lock().unwrap().ensure_release_tags,
        vec!["v1", "v0"]
    );
}

// ---------------------------------------------------------------------------
// Detect, repo sync (with real git clone/push), and org sync tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn detect_and_org_sync_full_and_incremental_modes() {
    let work = tempdir().unwrap();

    // Incremental skip does not touch dst
    let src = FakePlatform::new("github");
    let dst = FakePlatform::new("gitee");
    src.state
        .lock()
        .unwrap()
        .default_branches
        .insert("repo1".into(), "main".into());
    src.state
        .lock()
        .unwrap()
        .shas
        .insert(("repo1".into(), "main".into()), Some("abc123".into()));

    let ctx = Arc::new(SyncContext::new(
        src.clone(),
        dst.clone(),
        work.path().to_path_buf(),
    ));
    let mut state = BTreeMap::new();
    state.insert(
        "repo1".into(),
        StateEntry {
            src_sha: "abc123".into(),
            dst_sha: Some("abc123".into()),
        },
    );
    let summary = sync_org(
        ctx,
        "s",
        "d",
        OrgSyncOptions {
            repo_names: vec!["repo1".into()],
            state,
            incremental: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(summary.skipped, vec!["repo1"]);
    assert!(dst.state.lock().unwrap().branch_sha_calls.is_empty());
    assert!(dst.state.lock().unwrap().ensure_repo_calls.is_empty());
    assert_eq!(summary.state_updates["repo1"].src_sha, "abc123");

    // Full sync ignores stale state and detects difference
    let src = FakePlatform::new("github");
    let dst = FakePlatform::new("gitee");
    src.state
        .lock()
        .unwrap()
        .shas
        .insert(("repo1".into(), "main".into()), Some("abc".into()));
    dst.state
        .lock()
        .unwrap()
        .shas
        .insert(("repo1".into(), "main".into()), Some("xyz".into()));
    let ctx = SyncContext::new(src, dst, work.path().to_path_buf());
    let entry = StateEntry {
        src_sha: "abc".into(),
        dst_sha: Some("abc".into()),
    };
    let det = detect_repo(
        RepoRef::new("repo1", "main"),
        "s",
        "d",
        &ctx,
        Some(&entry),
        false,
    )
    .await;
    assert!(matches!(
        det.outcome,
        DetectOutcome::Sync {
            src_sha: Some(ref s),
            git_up_to_date: false
        } if s == "abc"
    ));

    // Rejects unsupported release platform pair up front
    let src = FakePlatform::with_releases("github", true, false);
    let dst = FakePlatform::with_releases("gitlab", false, false);
    let mut ctx = SyncContext::new(src, dst, work.path().to_path_buf());
    ctx.sync_releases = true;
    let err = sync_org(
        Arc::new(ctx),
        "s",
        "d",
        OrgSyncOptions {
            repo_names: vec!["repo1".into()],
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert!(err
        .to_string()
        .contains("gitlab cannot be a release destination"));
}

#[tokio::test]
async fn org_sync_named_resolution_uses_bulk_listing_threshold() {
    let work = tempdir().unwrap();

    // >= 4 names -> single list_repos call, fallback default_branch only for unlisted names
    let src = FakePlatform::new("github");
    let dst = FakePlatform::new("gitee");
    {
        let mut s = src.state.lock().unwrap();
        s.repos = vec![RepoRef::new("repo1", "main")];
        s.default_branches
            .insert("elsewhere".into(), "trunk".into());
        for (n, b) in [
            ("repo1", "main"),
            ("elsewhere", "trunk"),
            ("x", "master"),
            ("y", "master"),
        ] {
            s.shas.insert((n.into(), b.into()), Some("same".into()));
            dst.state
                .lock()
                .unwrap()
                .shas
                .insert((n.into(), b.into()), Some("same".into()));
        }
    }
    let ctx = Arc::new(SyncContext::new(
        src.clone(),
        dst.clone(),
        work.path().to_path_buf(),
    ));
    let summary = sync_org(
        ctx,
        "s",
        "d",
        OrgSyncOptions {
            repo_names: vec!["repo1".into(), "elsewhere".into(), "x".into(), "y".into()],
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(summary.skipped.len(), 4);
    assert_eq!(src.state.lock().unwrap().list_repos_calls, 1);
    assert_eq!(
        src.state.lock().unwrap().default_branch_calls,
        vec!["elsewhere", "x", "y"]
    );

    // < 4 names -> does not call list_repos
    let src2 = FakePlatform::new("github");
    let dst2 = FakePlatform::new("gitee");
    src2.state
        .lock()
        .unwrap()
        .default_branches
        .insert("repo1".into(), "main".into());
    src2.state
        .lock()
        .unwrap()
        .shas
        .insert(("repo1".into(), "main".into()), Some("same".into()));
    dst2.state
        .lock()
        .unwrap()
        .shas
        .insert(("repo1".into(), "main".into()), Some("same".into()));
    let ctx2 = Arc::new(SyncContext::new(
        src2.clone(),
        dst2,
        work.path().to_path_buf(),
    ));
    sync_org(
        ctx2,
        "s",
        "d",
        OrgSyncOptions {
            repo_names: vec!["repo1".into()],
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(src2.state.lock().unwrap().list_repos_calls, 0);
}

#[tokio::test]
async fn end_to_end_real_git_mirror_empty_repo_and_releases() {
    let src_git = tempdir().unwrap();
    let dst_git = tempdir().unwrap();
    let work = tempdir().unwrap();

    let sha =
        create_bare_repo_with_commit(src_git.path(), "src-org", "alpha", "main", Some("v1.0.0"));
    create_empty_bare_repo(src_git.path(), "src-org", "empty-repo");

    let src = FakePlatform::with_releases("github", true, false);
    let dst = FakePlatform::with_releases("gitee", false, true);
    {
        let mut s = src.state.lock().unwrap();
        s.git_base = Some(src_git.path().to_path_buf());
        s.repos = vec![
            RepoRef::new("alpha", "main"),
            RepoRef::new("empty-repo", "master"),
        ];
        s.shas
            .insert(("alpha".into(), "main".into()), Some(sha.clone()));
        s.shas.insert(("empty-repo".into(), "master".into()), None);
        let mut r = Release::new("v1.0.0");
        r.assets = vec![ReleaseAsset::new("bin.tar.gz", 1)];
        s.releases = vec![r];
    }
    {
        let mut d = dst.state.lock().unwrap();
        d.git_base = Some(dst_git.path().to_path_buf());
        d.release_created = true;
    }

    let mut ctx = SyncContext::new(src.clone(), dst.clone(), work.path().to_path_buf());
    ctx.sync_releases = true;
    ctx.retry_delay = Duration::from_millis(1);
    let ctx = Arc::new(ctx);

    let summary = sync_org(
        ctx.clone(),
        "src-org",
        "dst-org",
        OrgSyncOptions {
            num_workers: 2,
            ..Default::default()
        },
    )
    .await
    .unwrap();

    assert_eq!(summary.total, 2);
    assert_eq!(summary.mirrored.len(), 2); // empty-repo also had release created!
    assert!(summary.failed.is_empty());

    // Confirm real git commit & tag arrived in destination bare repo!
    let dst_alpha = dst_git.path().join("dst-org").join("alpha.git");
    let dst_sha = run_git_sync(&["rev-parse", "refs/heads/main"], Some(&dst_alpha));
    assert_eq!(dst_sha, sha);
    let dst_tags = run_git_sync(&["tag", "-l"], Some(&dst_alpha));
    assert_eq!(dst_tags, "v1.0.0");

    // Verify clean second run with sync_releases=true: git_up_to_date skips clone+push,
    // logs "up to date, 1 release(s) already there".
    dst.state
        .lock()
        .unwrap()
        .shas
        .insert(("alpha".into(), "main".into()), Some(sha.clone()));
    dst.state.lock().unwrap().release_created = false;
    dst.state.lock().unwrap().existing_assets = vec![ReleaseAsset {
        name: "bin.tar.gz".into(),
        size: 1,
        download_url: String::new(),
        id: "9".into(),
    }];
    let res = sync_repo(
        &RepoRef::new("alpha", "main"),
        "src-org",
        "dst-org",
        &ctx,
        Some(sha.clone()),
        true,
    )
    .await;
    assert_eq!(res.status, SyncStatus::Skipped);
    assert_eq!(res.detail, "up to date, 1 release(s) already there");

    // Verify release failure fails repo & drops src_sha so state is not updated.
    dst.state.lock().unwrap().fail_releases = true;
    let failed = sync_repo(
        &RepoRef::new("alpha", "main"),
        "src-org",
        "dst-org",
        &ctx,
        Some(sha),
        true,
    )
    .await;
    assert_eq!(failed.status, SyncStatus::Failed);
    assert!(failed.src_sha.is_none());
    assert!(failed.detail.contains("release boom"));

    // Verify GITHUB_STEP_SUMMARY and GITHUB_OUTPUT formatting.
    let ci_dir = tempdir().unwrap();
    let step_path = ci_dir.path().join("summary.txt");
    let out_path = ci_dir.path().join("output.txt");
    append_github_step_summary(&step_path, &summary).unwrap();
    append_github_output(&out_path, &summary).unwrap();
    assert_eq!(
        std::fs::read_to_string(&step_path).unwrap(),
        "Mirrored 2, skipped 0, failed 0 (total 2)\n"
    );
    assert_eq!(
        std::fs::read_to_string(&out_path).unwrap(),
        "mirrored=2\nskipped=0\nfailed=0\ntotal=2\n"
    );
}

#[tokio::test]
async fn cnb_platform_repo_and_presigned_release_upload_and_prune() {
    let created_repo = Arc::new(Mutex::new(false));
    let created_repo_h = Arc::clone(&created_repo);
    let uploaded_bytes = Arc::new(Mutex::new(Vec::<u8>::new()));
    let uploaded_bytes_h = Arc::clone(&uploaded_bytes);
    let verified_calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let verified_calls_h = Arc::clone(&verified_calls);
    let deleted_releases = Arc::new(Mutex::new(Vec::<String>::new()));
    let deleted_releases_h = Arc::clone(&deleted_releases);
    let put_had_auth = Arc::new(Mutex::new(false));
    let put_had_auth_h = Arc::clone(&put_had_auth);

    let (base, recorded) = spawn_mock_server(move |req| {
        let target = req.target.as_str();
        let method = req.method.as_str();

        if method == "GET" && target.starts_with("/farfarfun/-/repos?page=1") {
            return MockResp::json(200, r#"[{"name":"funspk"}]"#);
        }
        if method == "GET" && target.starts_with("/farfarfun/-/repos?page=2") {
            return MockResp::json(200, r#"[]"#);
        }
        if method == "GET" && target == "/farfarfun/funspk/-/git/head" {
            return MockResp::json(200, r#"{"name":"refs/heads/master","protected":false}"#);
        }
        if method == "GET" && target == "/farfarfun/funspk/-/git/branches/master" {
            return MockResp::json(200, r#"{"name":"master","commit":{"sha":"deadbeef"}}"#);
        }
        if method == "GET" && target == "/farfarfun/funspk" {
            let exists = *created_repo_h.lock().unwrap();
            return if exists {
                MockResp::json(200, r#"{"name":"funspk"}"#)
            } else {
                MockResp::text(404, "not found")
            };
        }
        if method == "POST" && target == "/farfarfun/-/repos" {
            *created_repo_h.lock().unwrap() = true;
            return MockResp::json(201, r#"{"name":"funspk"}"#);
        }
        if method == "GET" && target == "/farfarfun/funspk/-/releases/tags/v2.0.0" {
            return MockResp::text(404, "not found");
        }
        if method == "POST" && target == "/farfarfun/funspk/-/releases" {
            // Live CNB Go API returns `"assets": null` on freshly created releases.
            return MockResp::json(201, r#"{"id":"rel-2","tag_name":"v2.0.0","assets":null}"#);
        }
        if method == "GET" && target == "/farfarfun/funspk/-/releases/rel-2" {
            return MockResp::json(200, r#"{"id":"rel-2","tag_name":"v2.0.0","assets":[]}"#);
        }
        if method == "POST" && target == "/farfarfun/funspk/-/releases/rel-2/asset-upload-url" {
            return MockResp::json(
                201,
                r#"{"upload_url":"/presigned-put/pkg.spk","verify_url":"/farfarfun/funspk/-/releases/rel-2/asset-upload-confirmation/tok/pkg.spk","expires_in_sec":300}"#,
            );
        }
        if method == "PUT" && target == "/presigned-put/pkg.spk" {
            if req.headers.contains_key("authorization") {
                *put_had_auth_h.lock().unwrap() = true;
            }
            *uploaded_bytes_h.lock().unwrap() = req.body.clone();
            return MockResp::text(200, "");
        }
        if method == "POST"
            && target.starts_with(
                "/farfarfun/funspk/-/releases/rel-2/asset-upload-confirmation/tok/pkg.spk",
            )
        {
            verified_calls_h.lock().unwrap().push(target.to_string());
            return MockResp::json(200, r#"{"ok":true}"#);
        }
        if method == "GET" && target.starts_with("/farfarfun/funspk/-/releases?page=1") {
            return MockResp::json(
                200,
                r#"[
                    {"id":"rel-2","tag_name":"v2.0.0","name":"v2","body":"","draft":false,"prerelease":false,"tag_commitish":"master","assets":[{"id":"a2","name":"pkg.spk","size":11,"url":"/dl/pkg.spk"}]},
                    {"id":"rel-1","tag_name":"v1.0.0","name":"v1","body":"","draft":false,"prerelease":false,"tag_commitish":"master","assets":[]}
                ]"#,
            );
        }
        if method == "GET" && target.starts_with("/farfarfun/funspk/-/releases?page=2") {
            return MockResp::json(200, r#"[]"#);
        }
        if method == "DELETE" && target == "/farfarfun/funspk/-/releases/rel-1" {
            deleted_releases_h.lock().unwrap().push("rel-1".to_string());
            return MockResp::text(200, "");
        }
        if method == "GET" && target == "/dl/pkg.spk" {
            return MockResp::bytes(200, b"hello-world".to_vec());
        }
        MockResp::text(404, &format!("unhandled {method} {target}"))
    })
    .await;

    let cnb = CnbPlatform::new("cnb-secret".to_string(), Duration::from_secs(5))
        .unwrap()
        .with_api_base(&base)
        .with_retry_delay(Duration::from_millis(1));

    assert_eq!(cnb.name(), "cnb");
    assert!(cnb.reads_releases());
    assert!(cnb.writes_releases());
    assert!(cnb.deletes_releases());
    assert_eq!(
        cnb.clone_url("farfarfun", "funspk"),
        "https://cnb:cnb-secret@cnb.cool/farfarfun/funspk.git"
    );

    let repos = cnb.list_repos("farfarfun").await.unwrap();
    assert_eq!(repos, vec![RepoRef::new("funspk", "master")]);
    assert_eq!(
        cnb.branch_sha("farfarfun", "funspk", "master")
            .await
            .unwrap(),
        Some("deadbeef".to_string())
    );
    cnb.ensure_repo("farfarfun", "funspk").await.unwrap();
    assert!(*created_repo.lock().unwrap());

    // Source has only v2.0.0 (with 1 asset), destination already has v1.0.0 too.
    // With prune=true and limit=1, v2.0.0 is uploaded and v1.0.0 is pruned.
    let src = FakePlatform::with_releases("github", true, false);
    {
        let mut s = src.state.lock().unwrap();
        let mut r2 = Release::new("v2.0.0");
        r2.target_commitish = "master".to_string();
        r2.assets = vec![ReleaseAsset::new("pkg.spk", 11)];
        let r1 = Release::new("v1.0.0");
        s.releases = vec![r2, r1];
    }

    let summary = sync_releases_with_prune(
        "funspk",
        "farfarfun",
        "farfarfun",
        src.as_ref(),
        &cnb,
        1,
        true,
        None,
    )
    .await
    .unwrap();

    assert_eq!(summary.releases_created, 1);
    assert_eq!(summary.assets_uploaded, 1);
    assert_eq!(summary.releases_deleted, 1);
    assert_eq!(summary.describe(), "1 release(s), 1 asset(s), 1 pruned");
    assert!(
        !*put_had_auth.lock().unwrap(),
        "presigned PUT must not carry Authorization header"
    );
    assert_eq!(*uploaded_bytes.lock().unwrap(), b"x"); // FakePlatform writes 1-byte "x"
    assert_eq!(
        *verified_calls.lock().unwrap(),
        vec!["/farfarfun/funspk/-/releases/rel-2/asset-upload-confirmation/tok/pkg.spk?ttl=0"]
    );
    assert_eq!(*deleted_releases.lock().unwrap(), vec!["rel-1"]);

    // Verify CNB can also act as a release source (download_asset).
    let dst_dir = tempdir().unwrap();
    let dl_path = dst_dir.path().join("pkg.spk");
    let listed = cnb.list_releases("farfarfun", "funspk").await.unwrap();
    assert_eq!(listed.len(), 2);
    cnb.download_asset(&listed[0].assets[0], &dl_path)
        .await
        .unwrap();
    assert_eq!(std::fs::read(&dl_path).unwrap(), b"hello-world");

    // Verify CNB Accept & Bearer Authorization headers were sent on API requests.
    let reqs = recorded.lock().unwrap();
    let create_req = reqs
        .iter()
        .find(|r| r.method == "POST" && r.target == "/farfarfun/-/repos")
        .unwrap();
    assert_eq!(
        create_req.headers.get("authorization").map(String::as_str),
        Some("Bearer cnb-secret")
    );
    assert_eq!(
        create_req.headers.get("accept").map(String::as_str),
        Some("application/vnd.cnb.api+json")
    );
}

#[tokio::test]
async fn codeup_region_platform_repos_branches_ensure_and_https_token() {
    let created_repo = Arc::new(Mutex::new(false));
    let created_repo_h = Arc::clone(&created_repo);

    let (base, recorded) = spawn_mock_server(move |req| {
        let target = req.target.as_str();
        let method = req.method.as_str();

        if method == "GET" && target.starts_with("/oapi/v1/codeup/repositories?page=1") {
            return MockResp::json(
                200,
                r#"{"success":true,"result":[
                    {"name":"funspk","path":"funspk","pathWithNamespace":"farfarfun/funspk","defaultBranch":"master","httpUrlToRepository":"https://farfarfun-cn-hangzhou.devops.aliyuncs.com/codeup/farfarfun/funspk.git"},
                    {"name":"other","path":"other","pathWithNamespace":"otherorg/other","defaultBranch":"main"}
                ]}"#,
            );
        }
        if method == "GET" && target.starts_with("/oapi/v1/codeup/repositories?page=2") {
            return MockResp::json(200, r#"{"success":true,"result":[]}"#);
        }
        if method == "GET" && target == "/oapi/v1/codeup/repositories/farfarfun%2Ffunspk" {
            let exists = *created_repo_h.lock().unwrap();
            return if exists {
                MockResp::json(
                    200,
                    r#"{"name":"funspk","path":"funspk","defaultBranch":"master","httpUrlToRepository":"https://farfarfun-cn-hangzhou.devops.aliyuncs.com/codeup/farfarfun/funspk.git"}"#,
                )
            } else {
                MockResp::text(404, "not found")
            };
        }
        if method == "POST"
            && target == "/oapi/v1/codeup/repositories?createParentPath=true"
        {
            *created_repo_h.lock().unwrap() = true;
            return MockResp::json(
                201,
                r#"{"result":{"name":"funspk","path":"funspk","defaultBranch":"master","httpUrlToRepository":"https://farfarfun-cn-hangzhou.devops.aliyuncs.com/codeup/farfarfun/funspk.git"}}"#,
            );
        }
        if method == "GET"
            && target == "/oapi/v1/codeup/repositories/farfarfun%2Ffunspk/branches/master"
        {
            return MockResp::json(
                200,
                r#"{"result":{"name":"master","commit":{"id":"abcdef1234"}}}"#,
            );
        }
        MockResp::text(404, &format!("unhandled {method} {target}"))
    })
    .await;

    let codeup = CodeupPlatform::new(
        "alice@example.com:pt-secret123".to_string(),
        "farfarfun-cn-hangzhou.devops.aliyuncs.com".to_string(),
        Duration::from_secs(5),
    )
    .unwrap()
    .with_api_base(&base)
    .with_retry_delay(Duration::from_millis(1));

    assert_eq!(codeup.name(), "codeup");
    assert!(!codeup.reads_releases());
    assert!(!codeup.writes_releases());

    // Before caching httpUrlToRepository, falls back to endpoint host + org/repo.git
    assert_eq!(
        codeup.clone_url("farfarfun", "funspk"),
        "https://alice%40example.com:pt-secret123@farfarfun-cn-hangzhou.devops.aliyuncs.com/farfarfun/funspk.git"
    );

    // ensure_repo creates via Region API and caches exact httpUrlToRepository
    codeup.ensure_repo("farfarfun", "funspk").await.unwrap();
    assert!(*created_repo.lock().unwrap());
    assert_eq!(
        codeup.push_url("farfarfun", "funspk"),
        "https://alice%40example.com:pt-secret123@farfarfun-cn-hangzhou.devops.aliyuncs.com/codeup/farfarfun/funspk.git"
    );

    // list_repos filters to matching org prefix
    let repos = codeup.list_repos("farfarfun").await.unwrap();
    assert_eq!(repos, vec![RepoRef::new("funspk", "master")]);
    assert_eq!(
        codeup.default_branch("farfarfun", "funspk").await.unwrap(),
        Some("master".to_string())
    );
    assert_eq!(
        codeup
            .branch_sha("farfarfun", "funspk", "master")
            .await
            .unwrap(),
        Some("abcdef1234".to_string())
    );

    // Verify x-yunxiao-token header contains ONLY the PAT (not the username prefix)
    let reqs = recorded.lock().unwrap();
    let create_req = reqs
        .iter()
        .find(|r| r.method == "POST" && r.target.starts_with("/oapi/v1/codeup/repositories"))
        .unwrap();
    assert_eq!(
        create_req
            .headers
            .get("x-yunxiao-token")
            .map(String::as_str),
        Some("pt-secret123")
    );
}
