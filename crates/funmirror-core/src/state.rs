//! Namespaced incremental sync state file persistence.
//!
//! State files use the JSON layout:
//! ```json
//! {
//!   "github/my-org::gitee/my-org": {
//!     "repo-a": {"src_sha": "abc123", "dst_sha": "abc123"}
//!   }
//! }
//! ```

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;

use fs2::FileExt;
use std::path::Path;

use serde_json::{Map, Value};

use crate::error::Result;
use crate::types::StateEntry;

/// Build the namespace key `<src-platform>/<src-org>::<dst-platform>/<dst-org>`.
pub fn state_namespace(
    src_platform: &str,
    src_org: &str,
    dst_platform: &str,
    dst_org: &str,
) -> String {
    format!("{src_platform}/{src_org}::{dst_platform}/{dst_org}")
}

/// Load a single namespace from `path`.
///
/// Returns an empty map if `path` is empty, does not exist, or the namespace is
/// missing / not a JSON object.
pub fn load_state(path: &Path, namespace: &str) -> Result<BTreeMap<String, StateEntry>> {
    if path.as_os_str().is_empty() || !path.exists() {
        return Ok(BTreeMap::new());
    }
    let content = fs::read_to_string(path)?;
    let root: Value = serde_json::from_str(&content)?;
    let Some(ns_obj) = root.get(namespace).and_then(Value::as_object) else {
        return Ok(BTreeMap::new());
    };
    let mut result = BTreeMap::new();
    for (repo, val) in ns_obj {
        if let Ok(entry) = serde_json::from_value::<StateEntry>(val.clone()) {
            result.insert(repo.clone(), entry);
        }
    }
    Ok(result)
}

/// Merge `updates` into `namespace` within `path`, preserving all other namespaces.
///
/// Creates parent directories if needed and writes sorted, 2-space indented JSON
/// with a trailing newline. No-op when `path` is empty.
pub fn save_state(
    path: &Path,
    namespace: &str,
    updates: &BTreeMap<String, StateEntry>,
) -> Result<()> {
    if path.as_os_str().is_empty() {
        return Ok(());
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let mut lock_path = path.as_os_str().to_os_string();
    lock_path.push(".lock");
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)?;
    FileExt::lock_exclusive(&lock)?;

    let mut root: BTreeMap<String, Value> = if path.exists() {
        let content = fs::read_to_string(path)?;
        serde_json::from_str(&content)?
    } else {
        BTreeMap::new()
    };

    let mut ns_map: BTreeMap<String, Value> = match root.get(namespace) {
        Some(Value::Object(obj)) => obj.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
        _ => BTreeMap::new(),
    };

    for (repo, entry) in updates {
        let mut entry_obj = Map::new();
        entry_obj.insert("src_sha".to_string(), Value::String(entry.src_sha.clone()));
        entry_obj.insert(
            "dst_sha".to_string(),
            match &entry.dst_sha {
                Some(sha) => Value::String(sha.clone()),
                None => Value::Null,
            },
        );
        // Sort keys inside entry object ("dst_sha" before "src_sha") to match Python sort_keys=True.
        let sorted_entry: BTreeMap<String, Value> = entry_obj.into_iter().collect();
        ns_map.insert(repo.clone(), serde_json::to_value(sorted_entry)?);
    }

    root.insert(namespace.to_string(), serde_json::to_value(ns_map)?);

    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer_pretty(temp.as_file_mut(), &root)?;
    temp.write_all(b"\n")?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|err| err.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn load_missing_and_empty_returns_empty() {
        let dir = tempdir().unwrap();
        assert!(
            load_state(&dir.path().join("nope.json"), "github/a::gitee/b")
                .unwrap()
                .is_empty()
        );
        assert!(load_state(Path::new(""), "github/a::gitee/b")
            .unwrap()
            .is_empty());
    }

    #[test]
    fn save_and_load_round_trip_and_namespaces() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("nested").join("state.json");

        let mut u1 = BTreeMap::new();
        u1.insert(
            "repo1".to_string(),
            StateEntry {
                src_sha: "old".to_string(),
                dst_sha: Some("old".to_string()),
            },
        );
        save_state(&path, "github/org::gitee/org", &u1).unwrap();

        let mut u2 = BTreeMap::new();
        u2.insert(
            "repo2".to_string(),
            StateEntry {
                src_sha: "new".to_string(),
                dst_sha: Some("new".to_string()),
            },
        );
        save_state(&path, "github/org::gitee/org", &u2).unwrap();

        let mut u3 = BTreeMap::new();
        u3.insert(
            "repo1".to_string(),
            StateEntry {
                src_sha: "gl-sha".to_string(),
                dst_sha: Some("gl-sha".to_string()),
            },
        );
        save_state(&path, "github/org::gitlab/org", &u3).unwrap();

        let gitee = load_state(&path, "github/org::gitee/org").unwrap();
        assert_eq!(gitee.len(), 2);
        assert_eq!(gitee["repo1"].src_sha, "old");
        assert_eq!(gitee["repo2"].src_sha, "new");

        let gitlab = load_state(&path, "github/org::gitlab/org").unwrap();
        assert_eq!(gitlab["repo1"].src_sha, "gl-sha");
    }

    #[test]
    fn save_empty_path_is_noop() {
        let mut u = BTreeMap::new();
        u.insert(
            "repo1".to_string(),
            StateEntry {
                src_sha: "abc".to_string(),
                dst_sha: None,
            },
        );
        save_state(Path::new(""), "ns", &u).unwrap();
    }

    #[test]
    fn concurrent_writers_preserve_namespaces() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("state.json");
        let barrier = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for n in 0..8 {
                let path = &path;
                let barrier = &barrier;
                scope.spawn(move || {
                    let updates = BTreeMap::from([(
                        "repo".to_string(),
                        StateEntry {
                            src_sha: n.to_string(),
                            dst_sha: None,
                        },
                    )]);
                    barrier.wait();
                    save_state(path, &format!("namespace-{n}"), &updates).unwrap();
                });
            }
        });
        for n in 0..8 {
            let data = load_state(&path, &format!("namespace-{n}")).unwrap();
            assert_eq!(data["repo"].src_sha, n.to_string());
        }
    }
}
