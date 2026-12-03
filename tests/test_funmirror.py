"""Integration tests for the Rust PyO3 Python extension and native CLI binary."""

from __future__ import annotations

import http.server
import importlib.metadata as metadata
import json
import os
import socketserver
import subprocess
import threading
from pathlib import Path

import pytest

import funmirror

REPO_ROOT = Path(__file__).resolve().parent.parent


def _cli_binary() -> Path:
    if env_bin := os.environ.get("FUNMIRROR_BIN"):
        p = Path(env_bin)
        if p.exists():
            return p
    target_roots = []
    if cargo_target := os.environ.get("CARGO_TARGET_DIR"):
        target_roots.append(Path(cargo_target))
    target_roots.append(REPO_ROOT / "target")
    try:
        meta = subprocess.run(
            ["cargo", "metadata", "--no-deps", "--format-version", "1"],
            cwd=str(REPO_ROOT),
            capture_output=True,
            text=True,
            check=True,
        )
        target_dir = json.loads(meta.stdout).get("target_directory")
        if target_dir:
            target_roots.append(Path(target_dir))
    except Exception:
        pass
    for root in target_roots:
        for profile in ("release", "debug"):
            candidate = root / profile / "funmirror"
            if candidate.exists():
                return candidate
    pytest.skip("native funmirror CLI binary not built yet")


# ---------------------------------------------------------------------------
# Wheel / metadata & API surface checks
# ---------------------------------------------------------------------------


def test_version_and_zero_runtime_deps_and_no_console_scripts():
    assert funmirror.__version__ == "0.8.1"
    dist = metadata.distribution("funmirror")
    assert dist.version == "0.8.1"
    assert not dist.requires, f"expected zero runtime deps, got {dist.requires}"
    console_scripts = [ep for ep in dist.entry_points if ep.group == "console_scripts"]
    assert not console_scripts, f"wheel must not install console_scripts: {console_scripts}"


def test_mirror_config_validation_and_defaults():
    cfg = funmirror.MirrorConfig("github", "gitee", "src-org", "dst-org")
    assert cfg.src_platform == "github"
    assert cfg.dst_platform == "gitee"
    assert cfg.workers == 8
    assert cfg.force is True
    assert cfg.incremental is False
    assert cfg.sync_releases is False
    assert cfg.release_limit == 0
    assert cfg.prune_releases is False
    assert cfg.timeout == 30

    cnb_cfg = funmirror.MirrorConfig(
        "github",
        "cnb",
        "src-org",
        "dst-org",
        sync_releases=True,
        release_limit=5,
        prune_releases=True,
    )
    assert cnb_cfg.dst_platform == "cnb"
    assert cnb_cfg.prune_releases is True

    codeup_cfg = funmirror.MirrorConfig(
        "github",
        "codeup",
        "src-org",
        "dst-org",
        dst_endpoint="farfarfun-cn-hangzhou.devops.aliyuncs.com",
        dst_token="user:pt-xxx",
    )
    assert codeup_cfg.dst_platform == "codeup"
    assert codeup_cfg.dst_endpoint == "farfarfun-cn-hangzhou.devops.aliyuncs.com"

    with pytest.raises(ValueError, match="unknown platform"):
        funmirror.MirrorConfig("bitbucket", "gitee", "a", "b")


def test_release_sync_summary_behavior():
    empty = funmirror.ReleaseSyncSummary()
    assert not empty
    assert empty.describe() == ""

    checked = funmirror.ReleaseSyncSummary(releases_checked=3)
    assert not checked
    assert checked.describe() == "3 release(s) already there"

    changed = funmirror.ReleaseSyncSummary(releases_created=1, assets_uploaded=2, releases_checked=2)
    assert bool(changed) is True
    assert changed.describe() == "1 release(s), 2 asset(s)"

    pruned = funmirror.ReleaseSyncSummary(releases_deleted=2)
    assert bool(pruned) is True
    assert pruned.releases_deleted == 2
    assert pruned.describe() == "2 pruned"


def test_state_helpers_round_trip_and_namespace_isolation(tmp_path: Path):
    ns_a = funmirror.state_namespace("github", "my-org", "gitee", "my-org")
    ns_b = funmirror.state_namespace("github", "my-org", "gitlab", "my-org")
    assert ns_a == "github/my-org::gitee/my-org"

    state_path = str(tmp_path / "nested" / "state.json")
    assert funmirror.load_state(state_path, ns_a) == {}
    assert funmirror.load_state("", ns_a) == {}

    funmirror.save_state(state_path, ns_a, {"repo1": {"src_sha": "aaa", "dst_sha": "aaa"}})
    funmirror.save_state(state_path, ns_a, {"repo2": {"src_sha": "bbb", "dst_sha": "bbb"}})
    funmirror.save_state(state_path, ns_b, {"repo1": {"src_sha": "ccc", "dst_sha": "ccc"}})

    assert funmirror.load_state(state_path, ns_a) == {
        "repo1": {"src_sha": "aaa", "dst_sha": "aaa"},
        "repo2": {"src_sha": "bbb", "dst_sha": "bbb"},
    }
    assert funmirror.load_state(state_path, ns_b) == {
        "repo1": {"src_sha": "ccc", "dst_sha": "ccc"},
    }

    # Empty path is a no-op
    funmirror.save_state("", ns_a, {"repo1": {"src_sha": "x", "dst_sha": None}})


def test_gitee_requires_key_file_and_release_pair_validation():
    with pytest.raises(ValueError, match="gitee requires"):
        funmirror.mirror_org(
            src_platform="github",
            dst_platform="gitee",
            src_org="a",
            dst_org="b",
            repo_names=["r1"],
        )

    with pytest.raises(ValueError, match="cannot be a release destination"):
        funmirror.mirror_org(
            src_platform="github",
            dst_platform="gitlab",
            src_org="a",
            dst_org="b",
            repo_names=["r1"],
            sync_releases=True,
        )

    with pytest.raises(funmirror.ReleasesUnsupported, match="cannot write releases"):
        funmirror.sync_releases(
            "r1",
            "a",
            "b",
            src_platform="github",
            dst_platform="gitlab",
        )


# ---------------------------------------------------------------------------
# End-to-end offline mock GitLab <-> GitLab test via Python API & Native CLI
# ---------------------------------------------------------------------------


def _start_mock_gitlab_server():
    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, fmt, *args):
            pass

        def _send_json(self, code: int, payload):
            raw = json.dumps(payload).encode()
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)

        def do_GET(self):
            if self.path.startswith("/api/v4/groups/src-org/projects"):
                if self.path.endswith("&page=1"):
                    self._send_json(
                        200,
                        [
                            {"path": "repo-a", "default_branch": "main"},
                            {"path": "repo-b", "default_branch": "main"},
                        ],
                    )
                else:
                    self._send_json(200, [])
            elif self.path == "/api/v4/projects/src-org%2Frepo-a/repository/branches/main":
                self._send_json(200, {"commit": {"id": "sha-a"}})
            elif self.path == "/api/v4/projects/src-org%2Frepo-b/repository/branches/main":
                self._send_json(200, {"commit": {"id": "sha-b"}})
            elif self.path == "/api/v4/projects/dst-org%2Frepo-a/repository/branches/main":
                self._send_json(200, {"commit": {"id": "sha-a"}})
            elif self.path == "/api/v4/projects/dst-org%2Frepo-b/repository/branches/main":
                self._send_json(200, {"commit": {"id": "sha-b"}})
            else:
                self._send_json(404, {"message": "not found"})

    class ReusableServer(socketserver.ThreadingMixIn, http.server.HTTPServer):
        allow_reuse_address = True

    server = ReusableServer(("127.0.0.1", 0), Handler)
    host, port = server.server_address
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    return server, f"http://{host}:{port}"


def test_python_mirror_org_and_state_file_offline(tmp_path: Path):
    server, endpoint = _start_mock_gitlab_server()
    try:
        state_file = tmp_path / "state.json"
        cfg = funmirror.MirrorConfig(
            "gitlab",
            "gitlab",
            "src-org",
            "dst-org",
            src_endpoint=endpoint,
            dst_endpoint=endpoint,
            state_file=str(state_file),
            workers=2,
            detect_workers=4,
        )
        summary = funmirror.mirror_org(cfg)
        assert summary.ok is True
        assert summary.total == 2
        assert sorted(summary.skipped) == ["repo-a", "repo-b"]
        assert summary.mirrored == []
        assert summary.failed == []
        assert summary.summary == "Mirrored 0, skipped 2, failed 0 (total 2)"
        assert summary.to_dict()["total"] == 2

        # State file was written with confirmed SHAs
        ns = funmirror.state_namespace("gitlab", "src-org", "gitlab", "dst-org")
        saved = funmirror.load_state(str(state_file), ns)
        assert saved == {
            "repo-a": {"src_sha": "sha-a", "dst_sha": "sha-a"},
            "repo-b": {"src_sha": "sha-b", "dst_sha": "sha-b"},
        }

        # Incremental run skips using state file
        inc = funmirror.mirror_org(
            src_platform="gitlab",
            dst_platform="gitlab",
            src_org="src-org",
            dst_org="dst-org",
            src_endpoint=endpoint,
            dst_endpoint=endpoint,
            state_file=str(state_file),
            incremental=True,
        )
        assert inc.ok is True
        assert sorted(inc.skipped) == ["repo-a", "repo-b"]
    finally:
        server.shutdown()
        server.server_close()


def test_native_cli_version_help_errors_and_e2e(tmp_path: Path):
    cli = _cli_binary()

    ver = subprocess.run([str(cli), "--version"], capture_output=True, text=True, check=True)
    assert "0.8.1" in ver.stdout

    hlp = subprocess.run([str(cli), "--help"], capture_output=True, text=True, check=True)
    assert "mirror" in hlp.stdout

    m_hlp = subprocess.run([str(cli), "mirror", "--help"], capture_output=True, text=True, check=True)
    for flag in (
        "--src-platform",
        "--dst-platform",
        "--src-org",
        "--dst-org",
        "--src-token",
        "--dst-token",
        "--src-key-file",
        "--dst-key-file",
        "--src-endpoint",
        "--dst-endpoint",
        "--repo-names",
        "--workers",
        "--detect-workers",
        "--force",
        "--no-force",
        "--state-file",
        "--incremental",
        "--sync-releases",
        "--no-sync-releases",
        "--release-limit",
        "--timeout",
    ):
        assert flag in m_hlp.stdout

    bad = subprocess.run(
        [
            str(cli),
            "mirror",
            "--src-platform",
            "unknown",
            "--dst-platform",
            "gitee",
            "--src-org",
            "a",
            "--dst-org",
            "b",
        ],
        capture_output=True,
        text=True,
    )
    assert bad.returncode == 2

    # End-to-end CLI run against local mock GitLab + GITHUB_STEP_SUMMARY & GITHUB_OUTPUT
    server, endpoint = _start_mock_gitlab_server()
    try:
        step_summary = tmp_path / "step_summary.txt"
        gh_output = tmp_path / "gh_output.txt"
        state_file = tmp_path / "cli_state.json"
        env = os.environ.copy()
        env["GITHUB_STEP_SUMMARY"] = str(step_summary)
        env["GITHUB_OUTPUT"] = str(gh_output)

        proc = subprocess.run(
            [
                str(cli),
                "mirror",
                "--src-platform",
                "gitlab",
                "--dst-platform",
                "gitlab",
                "--src-org",
                "src-org",
                "--dst-org",
                "dst-org",
                "--src-endpoint",
                endpoint,
                "--dst-endpoint",
                endpoint,
                "--state-file",
                str(state_file),
                "--workers",
                "2",
                "--no-force",
            ],
            env=env,
            capture_output=True,
            text=True,
        )
        assert proc.returncode == 0, proc.stderr
        expected = "Mirrored 0, skipped 2, failed 0 (total 2)"
        assert expected in proc.stdout
        assert step_summary.read_text().strip() == expected
        assert gh_output.read_text() == "mirrored=0\nskipped=2\nfailed=0\ntotal=2\n"
    finally:
        server.shutdown()
        server.server_close()
