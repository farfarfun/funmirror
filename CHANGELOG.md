# Changelog

## 0.8.1

- Fix CNB release deserialization when CNB's Go API returns `"assets": null` on freshly created releases (`funmirror-core` 0.2.1).

## 0.8.0

- **CNB (`cnb.cool`) platform support (`--src-platform cnb` / `--dst-platform cnb`)**: full Git HTTPS Token mirroring plus Release & presigned asset reading, writing, and deletion (`funmirror-core` 0.2.0).
- **Release pruning (`--prune-releases` / `prune_releases=True`)**: optionally remove stale destination releases outside the kept `--release-limit` window on destinations that support deleting releases (such as CNB), keeping destination storage bounded while retaining full history on the source.
- **Aliyun Yunxiao Codeup platform support (`--src-platform codeup` / `--dst-platform codeup`)**: supports Region edition (`--dst-endpoint <org-domain>.devops.aliyuncs.com`) and Central edition via `x-yunxiao-token`, HTTPS Token Git auth (`<username>:<pat>` or bare `<pat>`), cached `httpUrlToRepository`, and automatic repo/group creation (`createParentPath=true`).

## 0.7.0

Rewrite `funmirror` in Rust with the 3-crate workspace architecture (`funmirror-core`, `funmirror`, `funmirror-py`):

- **Rust core (`funmirror-core` 0.1.0)**: pure-rustls async engine built on `reqwest` + `tokio` implementing all four platforms (`github`, `gitee`, `gitlab`, `gitcode`), two-phase Semaphore-bounded detect/sync concurrency, Gitee WAF throttling + parallel `git ls-remote` head lookups, bulk `--repo-names` org listing resolution, namespaced incremental state files, and streaming GitHub -> Gitee release/asset mirroring.
- **Standalone native CLI (`funmirror` 0.7.0)**: static `clap` binary preserving all `funmirror mirror` options (plus `--timeout`), `GITHUB_STEP_SUMMARY` / `GITHUB_OUTPUT` integration, and exit codes. Distributed via `cargo install`, APT (`.deb`), Homebrew, and GitHub Releases.
- **Zero-dependency Python package (`funmirror` 0.7.0)**: PyO3 (`abi3-py312`) + maturin wheel with zero runtime dependencies (`dependencies = []`) and no `console_scripts` entry point, exposing `mirror_org`, `sync_repo`, `sync_releases`, `MirrorConfig`, `MirrorSummary`, `RepoResult`, `ReleaseSyncSummary`, and state helpers.

## 0.6.0

Full syncs were spending nearly all of their wall clock waiting, not working.
Measured on a 139-repo org: 164s of a 173s run went on the detect phase, and
almost none of it on anything useful.

- Read Gitee branch heads with `git ls-remote` instead of
  `GET /repos/{org}/{repo}/branches/{branch}`. Every Gitee REST call is
  serialized behind a 0.5s minimum interval to stay clear of the API's WAF, and
  a full sync needs exactly one head per repo -- so 139 repos cost ~140s of
  pure waiting. The git transport answers the same question without that limit,
  eight lookups at a time.
- Resolve `--repo-names` from a single org listing rather than one
  `default_branch` call per name. That loop was sequential and ran before the
  pipeline started, on incremental runs too: ~20s for 139 names, now two calls.
  Names the listing doesn't cover are still asked about individually.
- Don't let a ref lookup block on a prompt nobody can answer. `BatchMode=yes`
  for ssh, no credential helper, and any inherited `GIT_ASKPASS` dropped --
  an editor's helper was observed hanging a single lookup for two full minutes
  while holding one of the eight slots.
- `git_env()` returns nothing when no SSH key is configured. It used to build
  `ssh -i  -o StrictHostKeyChecking=no ...`, where `-i` eats the `-o` after it
  and the option quietly goes missing.

## 0.5.1

- Have the release pass log a line even when nothing moved, so a clean run
  doesn't read exactly like one that never happened.

## 0.5.0

- Mirror releases and their attached files (`--sync-releases`).
- Migrate the `funmirror` command-line interface from argparse to Typer while
  retaining the `mirror` command and its existing options.
