//! Python extension module (`funmirror._funmirror`) backed by `funmirror-core`.
//!
//! Deliberately does NOT depend on the `funmirror` CLI crate: PyPI wheels ship
//! only the zero-dependency Python API, while the CLI binary is distributed via
//! apt / brew / cargo / GitHub Releases.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;

use funmirror_core::{
    load_state as core_load_state, make_platform, mirror_org as core_mirror_org,
    save_state as core_save_state, state_namespace as core_state_namespace,
    sync_releases_with_prune as core_sync_releases_with_prune, sync_repo as core_sync_repo,
    MirrorConfig as CoreMirrorConfig, MirrorError, MirrorSummary as CoreMirrorSummary,
    PlatformConfig, PlatformKind, ReleaseSyncSummary as CoreReleaseSyncSummary, RepoRef,
    StateEntry, SyncContext, SyncResult as CoreSyncResult,
};
use pyo3::create_exception;
use pyo3::exceptions::{PyRuntimeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyModule};

create_exception!(_funmirror, ReleasesUnsupported, PyRuntimeError);

fn to_py_err(err: MirrorError) -> PyErr {
    match err {
        MirrorError::InvalidPlatform(_) | MirrorError::InvalidConfig(_) => {
            PyValueError::new_err(err.to_string())
        }
        MirrorError::ReleasesUnsupported(msg) => ReleasesUnsupported::new_err(msg),
        other => PyRuntimeError::new_err(other.to_string()),
    }
}

fn parse_platform(name: &str) -> PyResult<PlatformKind> {
    PlatformKind::from_str(name).map_err(to_py_err)
}

fn block_on_tokio<F, T>(fut: F) -> Result<T, MirrorError>
where
    F: std::future::Future<Output = Result<T, MirrorError>>,
{
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(fut)
}

/// Configuration for mirroring repositories between two hosting platforms.
#[pyclass(from_py_object)]
#[derive(Clone)]
pub struct MirrorConfig {
    #[pyo3(get, set)]
    pub src_platform: String,
    #[pyo3(get, set)]
    pub dst_platform: String,
    #[pyo3(get, set)]
    pub src_org: String,
    #[pyo3(get, set)]
    pub dst_org: String,
    #[pyo3(get, set)]
    pub src_token: String,
    #[pyo3(get, set)]
    pub dst_token: String,
    #[pyo3(get, set)]
    pub src_key_file: String,
    #[pyo3(get, set)]
    pub dst_key_file: String,
    #[pyo3(get, set)]
    pub src_endpoint: String,
    #[pyo3(get, set)]
    pub dst_endpoint: String,
    #[pyo3(get, set)]
    pub repo_names: Vec<String>,
    #[pyo3(get, set)]
    pub workers: usize,
    #[pyo3(get, set)]
    pub detect_workers: Option<usize>,
    #[pyo3(get, set)]
    pub force: bool,
    #[pyo3(get, set)]
    pub state_file: Option<String>,
    #[pyo3(get, set)]
    pub incremental: bool,
    #[pyo3(get, set)]
    pub sync_releases: bool,
    #[pyo3(get, set)]
    pub release_limit: usize,
    #[pyo3(get, set)]
    pub prune_releases: bool,
    #[pyo3(get, set)]
    pub timeout: u64,
}

#[pymethods]
impl MirrorConfig {
    #[new]
    #[pyo3(signature = (
        src_platform,
        dst_platform,
        src_org,
        dst_org,
        *,
        src_token = "",
        dst_token = "",
        src_key_file = "",
        dst_key_file = "",
        src_endpoint = "",
        dst_endpoint = "",
        repo_names = None,
        workers = 8,
        detect_workers = None,
        force = true,
        state_file = None,
        incremental = false,
        sync_releases = false,
        release_limit = 0,
        prune_releases = false,
        timeout = 30,
    ))]
    #[allow(clippy::too_many_arguments)]
    fn new(
        src_platform: &str,
        dst_platform: &str,
        src_org: &str,
        dst_org: &str,
        src_token: &str,
        dst_token: &str,
        src_key_file: &str,
        dst_key_file: &str,
        src_endpoint: &str,
        dst_endpoint: &str,
        repo_names: Option<Vec<String>>,
        workers: usize,
        detect_workers: Option<usize>,
        force: bool,
        state_file: Option<String>,
        incremental: bool,
        sync_releases: bool,
        release_limit: usize,
        prune_releases: bool,
        timeout: u64,
    ) -> PyResult<Self> {
        let src_kind = parse_platform(src_platform)?;
        let dst_kind = parse_platform(dst_platform)?;
        Ok(Self {
            src_platform: src_kind.as_str().to_string(),
            dst_platform: dst_kind.as_str().to_string(),
            src_org: src_org.to_string(),
            dst_org: dst_org.to_string(),
            src_token: src_token.to_string(),
            dst_token: dst_token.to_string(),
            src_key_file: src_key_file.to_string(),
            dst_key_file: dst_key_file.to_string(),
            src_endpoint: src_endpoint.to_string(),
            dst_endpoint: dst_endpoint.to_string(),
            repo_names: repo_names.unwrap_or_default(),
            workers,
            detect_workers,
            force,
            state_file: state_file.filter(|s| !s.is_empty()),
            incremental,
            sync_releases,
            release_limit,
            prune_releases,
            timeout,
        })
    }

    fn __repr__(&self) -> String {
        format!(
            "MirrorConfig(src_platform={:?}, dst_platform={:?}, src_org={:?}, dst_org={:?}, workers={}, incremental={}, sync_releases={})",
            self.src_platform,
            self.dst_platform,
            self.src_org,
            self.dst_org,
            self.workers,
            self.incremental,
            self.sync_releases,
        )
    }
}

impl MirrorConfig {
    fn to_core(&self) -> PyResult<CoreMirrorConfig> {
        let src_kind = parse_platform(&self.src_platform)?;
        let dst_kind = parse_platform(&self.dst_platform)?;
        let mut cfg = CoreMirrorConfig::new(src_kind, dst_kind, &self.src_org, &self.dst_org);
        cfg.src_token = self.src_token.clone();
        cfg.dst_token = self.dst_token.clone();
        cfg.src_key_file = self.src_key_file.clone();
        cfg.dst_key_file = self.dst_key_file.clone();
        cfg.src_endpoint = self.src_endpoint.clone();
        cfg.dst_endpoint = self.dst_endpoint.clone();
        cfg.repo_names = self.repo_names.clone();
        cfg.workers = self.workers;
        cfg.detect_workers = self.detect_workers;
        cfg.force = self.force;
        cfg.state_file = self
            .state_file
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        cfg.incremental = self.incremental;
        cfg.sync_releases = self.sync_releases;
        cfg.release_limit = self.release_limit;
        cfg.prune_releases = self.prune_releases;
        cfg.timeout_secs = self.timeout;
        Ok(cfg)
    }
}

/// Result of syncing a single repository.
#[pyclass(from_py_object)]
#[derive(Clone)]
pub struct RepoResult {
    #[pyo3(get)]
    pub repo: String,
    #[pyo3(get)]
    pub status: String,
    #[pyo3(get)]
    pub detail: String,
    #[pyo3(get)]
    pub src_sha: Option<String>,
    #[pyo3(get)]
    pub dst_sha: Option<String>,
}

impl From<CoreSyncResult> for RepoResult {
    fn from(r: CoreSyncResult) -> Self {
        Self {
            repo: r.repo,
            status: r.status.as_str().to_string(),
            detail: r.detail,
            src_sha: r.src_sha,
            dst_sha: r.dst_sha,
        }
    }
}

#[pymethods]
impl RepoResult {
    fn to_dict<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let d = PyDict::new(py);
        d.set_item("repo", &self.repo)?;
        d.set_item("status", &self.status)?;
        d.set_item("detail", &self.detail)?;
        d.set_item("src_sha", &self.src_sha)?;
        d.set_item("dst_sha", &self.dst_sha)?;
        Ok(d)
    }

    fn __repr__(&self) -> String {
        format!(
            "RepoResult(repo={:?}, status={:?}, detail={:?})",
            self.repo, self.status, self.detail
        )
    }
}

/// Aggregated result of an organization mirror run.
#[pyclass(from_py_object)]
#[derive(Clone)]
pub struct MirrorSummary {
    #[pyo3(get)]
    pub total: usize,
    #[pyo3(get)]
    pub mirrored: Vec<String>,
    #[pyo3(get)]
    pub skipped: Vec<String>,
    #[pyo3(get)]
    pub failed: Vec<String>,
    #[pyo3(get)]
    pub results: Vec<RepoResult>,
    state_updates_inner: BTreeMap<String, StateEntry>,
    summary_text: String,
}

impl From<CoreMirrorSummary> for MirrorSummary {
    fn from(s: CoreMirrorSummary) -> Self {
        let summary_text = s.format_summary();
        let results = s.results.into_iter().map(RepoResult::from).collect();
        Self {
            total: s.total,
            mirrored: s.mirrored,
            skipped: s.skipped,
            failed: s.failed,
            results,
            state_updates_inner: s.state_updates,
            summary_text,
        }
    }
}

#[pymethods]
impl MirrorSummary {
    /// Formatted one-line summary (`Mirrored X, skipped Y, failed Z (total N)`).
    #[getter]
    fn summary(&self) -> &str {
        &self.summary_text
    }

    /// `True` when zero repositories failed.
    #[getter]
    fn ok(&self) -> bool {
        self.failed.is_empty()
    }

    /// Confirmed state updates mapping repo name -> `{"src_sha": ..., "dst_sha": ...}`.
    #[getter]
    fn state_updates<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        state_map_to_pydict(py, &self.state_updates_inner)
    }

    fn to_dict<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let d = PyDict::new(py);
        d.set_item("total", self.total)?;
        d.set_item("mirrored", &self.mirrored)?;
        d.set_item("skipped", &self.skipped)?;
        d.set_item("failed", &self.failed)?;
        d.set_item("summary", &self.summary_text)?;
        d.set_item("ok", self.failed.is_empty())?;
        d.set_item(
            "state_updates",
            state_map_to_pydict(py, &self.state_updates_inner)?,
        )?;
        Ok(d)
    }

    fn __repr__(&self) -> String {
        format!("MirrorSummary({:?})", self.summary_text)
    }
}

/// Summary of mirroring releases for a single repository.
#[pyclass(from_py_object)]
#[derive(Clone)]
pub struct ReleaseSyncSummary {
    #[pyo3(get)]
    pub releases_created: usize,
    #[pyo3(get)]
    pub assets_uploaded: usize,
    #[pyo3(get)]
    pub releases_checked: usize,
    #[pyo3(get)]
    pub releases_deleted: usize,
}

impl From<CoreReleaseSyncSummary> for ReleaseSyncSummary {
    fn from(s: CoreReleaseSyncSummary) -> Self {
        Self {
            releases_created: s.releases_created,
            assets_uploaded: s.assets_uploaded,
            releases_checked: s.releases_checked,
            releases_deleted: s.releases_deleted,
        }
    }
}

#[pymethods]
impl ReleaseSyncSummary {
    #[new]
    #[pyo3(signature = (releases_created = 0, assets_uploaded = 0, releases_checked = 0, releases_deleted = 0))]
    fn new(
        releases_created: usize,
        assets_uploaded: usize,
        releases_checked: usize,
        releases_deleted: usize,
    ) -> Self {
        Self {
            releases_created,
            assets_uploaded,
            releases_checked,
            releases_deleted,
        }
    }

    fn describe(&self) -> String {
        CoreReleaseSyncSummary {
            releases_created: self.releases_created,
            assets_uploaded: self.assets_uploaded,
            releases_checked: self.releases_checked,
            releases_deleted: self.releases_deleted,
        }
        .describe()
    }

    fn __bool__(&self) -> bool {
        self.releases_created > 0 || self.assets_uploaded > 0 || self.releases_deleted > 0
    }

    fn __repr__(&self) -> String {
        format!(
            "ReleaseSyncSummary(releases_created={}, assets_uploaded={}, releases_checked={}, releases_deleted={})",
            self.releases_created, self.assets_uploaded, self.releases_checked, self.releases_deleted
        )
    }
}

fn state_map_to_pydict<'py>(
    py: Python<'py>,
    map: &BTreeMap<String, StateEntry>,
) -> PyResult<Bound<'py, PyDict>> {
    let out = PyDict::new(py);
    for (repo, entry) in map {
        let item = PyDict::new(py);
        item.set_item("src_sha", &entry.src_sha)?;
        item.set_item("dst_sha", &entry.dst_sha)?;
        out.set_item(repo, item)?;
    }
    Ok(out)
}

/// Mirror an organization (or explicit subset of repos) between two hosting platforms.
///
/// Accepts either a pre-built `MirrorConfig` or keyword arguments.
#[pyfunction]
#[pyo3(signature = (
    config = None,
    *,
    src_platform = None,
    dst_platform = None,
    src_org = None,
    dst_org = None,
    src_token = "",
    dst_token = "",
    src_key_file = "",
    dst_key_file = "",
    src_endpoint = "",
    dst_endpoint = "",
    repo_names = None,
    workers = 8,
    detect_workers = None,
    force = true,
    state_file = None,
    incremental = false,
    sync_releases = false,
    release_limit = 0,
    prune_releases = false,
    timeout = 30,
))]
#[allow(clippy::too_many_arguments)]
fn mirror_org(
    py: Python<'_>,
    config: Option<MirrorConfig>,
    src_platform: Option<&str>,
    dst_platform: Option<&str>,
    src_org: Option<&str>,
    dst_org: Option<&str>,
    src_token: &str,
    dst_token: &str,
    src_key_file: &str,
    dst_key_file: &str,
    src_endpoint: &str,
    dst_endpoint: &str,
    repo_names: Option<Vec<String>>,
    workers: usize,
    detect_workers: Option<usize>,
    force: bool,
    state_file: Option<String>,
    incremental: bool,
    sync_releases: bool,
    release_limit: usize,
    prune_releases: bool,
    timeout: u64,
) -> PyResult<MirrorSummary> {
    let core_cfg = match config {
        Some(cfg) => cfg.to_core()?,
        None => {
            let sp = src_platform.ok_or_else(|| {
                PyValueError::new_err("src_platform is required when config is not provided")
            })?;
            let dp = dst_platform.ok_or_else(|| {
                PyValueError::new_err("dst_platform is required when config is not provided")
            })?;
            let so = src_org.ok_or_else(|| {
                PyValueError::new_err("src_org is required when config is not provided")
            })?;
            let do_ = dst_org.ok_or_else(|| {
                PyValueError::new_err("dst_org is required when config is not provided")
            })?;
            MirrorConfig::new(
                sp,
                dp,
                so,
                do_,
                src_token,
                dst_token,
                src_key_file,
                dst_key_file,
                src_endpoint,
                dst_endpoint,
                repo_names,
                workers,
                detect_workers,
                force,
                state_file,
                incremental,
                sync_releases,
                release_limit,
                prune_releases,
                timeout,
            )?
            .to_core()?
        }
    };

    let summary = py
        .detach(|| block_on_tokio(core_mirror_org(&core_cfg)))
        .map_err(to_py_err)?;
    Ok(MirrorSummary::from(summary))
}

/// Mirror a single repository between two hosting platforms.
#[pyfunction]
#[pyo3(signature = (
    src_platform,
    dst_platform,
    src_org,
    dst_org,
    repo_name,
    *,
    default_branch = "master",
    src_token = "",
    dst_token = "",
    src_key_file = "",
    dst_key_file = "",
    src_endpoint = "",
    dst_endpoint = "",
    force = true,
    sync_releases = false,
    release_limit = 0,
    prune_releases = false,
    timeout = 30,
    src_sha = None,
    git_up_to_date = false,
))]
#[allow(clippy::too_many_arguments)]
fn sync_repo(
    py: Python<'_>,
    src_platform: &str,
    dst_platform: &str,
    src_org: &str,
    dst_org: &str,
    repo_name: &str,
    default_branch: &str,
    src_token: &str,
    dst_token: &str,
    src_key_file: &str,
    dst_key_file: &str,
    src_endpoint: &str,
    dst_endpoint: &str,
    force: bool,
    sync_releases: bool,
    release_limit: usize,
    prune_releases: bool,
    timeout: u64,
    src_sha: Option<String>,
    git_up_to_date: bool,
) -> PyResult<RepoResult> {
    let src_cfg = PlatformConfig {
        kind: parse_platform(src_platform)?,
        token: src_token.to_string(),
        key_file: src_key_file.to_string(),
        endpoint: src_endpoint.to_string(),
        api_base: None,
        git_base: None,
    };
    let dst_cfg = PlatformConfig {
        kind: parse_platform(dst_platform)?,
        token: dst_token.to_string(),
        key_file: dst_key_file.to_string(),
        endpoint: dst_endpoint.to_string(),
        api_base: None,
        git_base: None,
    };
    let src_org = src_org.to_string();
    let dst_org = dst_org.to_string();
    let repo = RepoRef::new(repo_name, default_branch);

    let result = py
        .detach(move || {
            let src = make_platform(&src_cfg, timeout)?;
            let dst = make_platform(&dst_cfg, timeout)?;
            let workdir = tempfile::Builder::new().prefix("funmirror-").tempdir()?;
            let mut ctx = SyncContext::new(src, dst, workdir.path().to_path_buf());
            ctx.force = force;
            ctx.sync_releases = sync_releases;
            ctx.release_limit = release_limit;
            ctx.prune_releases = prune_releases;
            let ctx = Arc::new(ctx);
            block_on_tokio(async move {
                Ok(core_sync_repo(&repo, &src_org, &dst_org, &ctx, src_sha, git_up_to_date).await)
            })
        })
        .map_err(to_py_err)?;

    Ok(RepoResult::from(result))
}

/// Mirror releases and attachments for a single repository (e.g. GitHub -> Gitee).
#[pyfunction]
#[pyo3(signature = (
    repo_name,
    src_org,
    dst_org,
    *,
    src_platform = "github",
    dst_platform = "gitee",
    src_token = "",
    dst_token = "",
    src_key_file = "",
    dst_key_file = "",
    src_endpoint = "",
    dst_endpoint = "",
    limit = 0,
    prune = false,
    timeout = 30,
))]
#[allow(clippy::too_many_arguments)]
fn sync_releases(
    py: Python<'_>,
    repo_name: &str,
    src_org: &str,
    dst_org: &str,
    src_platform: &str,
    dst_platform: &str,
    src_token: &str,
    dst_token: &str,
    src_key_file: &str,
    dst_key_file: &str,
    src_endpoint: &str,
    dst_endpoint: &str,
    limit: usize,
    prune: bool,
    timeout: u64,
) -> PyResult<ReleaseSyncSummary> {
    let src_cfg = PlatformConfig {
        kind: parse_platform(src_platform)?,
        token: src_token.to_string(),
        key_file: src_key_file.to_string(),
        endpoint: src_endpoint.to_string(),
        api_base: None,
        git_base: None,
    };
    let dst_cfg = PlatformConfig {
        kind: parse_platform(dst_platform)?,
        token: dst_token.to_string(),
        key_file: dst_key_file.to_string(),
        endpoint: dst_endpoint.to_string(),
        api_base: None,
        git_base: None,
    };
    let repo_name = repo_name.to_string();
    let src_org = src_org.to_string();
    let dst_org = dst_org.to_string();

    let summary = py
        .detach(move || {
            let src = make_platform(&src_cfg, timeout)?;
            let dst = make_platform(&dst_cfg, timeout)?;
            if !src.reads_releases() {
                return Err(MirrorError::ReleasesUnsupported(format!(
                    "{} cannot read releases",
                    src.name()
                )));
            }
            if !dst.writes_releases() {
                return Err(MirrorError::ReleasesUnsupported(format!(
                    "{} cannot write releases",
                    dst.name()
                )));
            }
            block_on_tokio(async move {
                core_sync_releases_with_prune(
                    &repo_name,
                    &src_org,
                    &dst_org,
                    src.as_ref(),
                    dst.as_ref(),
                    limit,
                    prune,
                    None,
                )
                .await
            })
        })
        .map_err(to_py_err)?;

    Ok(ReleaseSyncSummary::from(summary))
}

/// Build a state-file namespace `<src-platform>/<src-org>::<dst-platform>/<dst-org>`.
#[pyfunction]
fn state_namespace(src_platform: &str, src_org: &str, dst_platform: &str, dst_org: &str) -> String {
    core_state_namespace(src_platform, src_org, dst_platform, dst_org)
}

/// Load a namespace's persisted sync state from `path`.
#[pyfunction]
fn load_state<'py>(py: Python<'py>, path: &str, namespace: &str) -> PyResult<Bound<'py, PyDict>> {
    let map = core_load_state(std::path::Path::new(path), namespace).map_err(to_py_err)?;
    state_map_to_pydict(py, &map)
}

/// Merge `updates` into `namespace` within `path`, preserving other namespaces.
#[pyfunction]
fn save_state(
    path: &str,
    namespace: &str,
    updates: HashMap<String, HashMap<String, Option<String>>>,
) -> PyResult<()> {
    let mut converted = BTreeMap::new();
    for (repo, fields) in updates {
        let src_sha = fields
            .get("src_sha")
            .and_then(|v| v.clone())
            .ok_or_else(|| {
                PyValueError::new_err(format!("state entry for {repo:?} missing 'src_sha'"))
            })?;
        let dst_sha = fields.get("dst_sha").and_then(|v| v.clone());
        converted.insert(repo, StateEntry { src_sha, dst_sha });
    }
    core_save_state(std::path::Path::new(path), namespace, &converted).map_err(to_py_err)
}

#[pymodule]
fn _funmirror(py: Python<'_>, module: &Bound<'_, PyModule>) -> PyResult<()> {
    pyo3_log::init();

    module.add("__version__", env!("CARGO_PKG_VERSION"))?;
    module.add("ReleasesUnsupported", py.get_type::<ReleasesUnsupported>())?;
    module.add_class::<MirrorConfig>()?;
    module.add_class::<RepoResult>()?;
    module.add_class::<MirrorSummary>()?;
    module.add_class::<ReleaseSyncSummary>()?;
    module.add_function(wrap_pyfunction!(mirror_org, module)?)?;
    module.add_function(wrap_pyfunction!(sync_repo, module)?)?;
    module.add_function(wrap_pyfunction!(sync_releases, module)?)?;
    module.add_function(wrap_pyfunction!(state_namespace, module)?)?;
    module.add_function(wrap_pyfunction!(load_state, module)?)?;
    module.add_function(wrap_pyfunction!(save_state, module)?)?;
    Ok(())
}
