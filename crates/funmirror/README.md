# funmirror

Fast native CLI for mirroring git repositories and releases between GitHub, Gitee, GitLab, and GitCode.

Single static binary with two-phase async concurrency, incremental state tracking, and GitHub -> Gitee release/asset mirroring.

```bash
cargo install funmirror
```

Prebuilt static binaries and `.deb` packages are also published on [GitHub Releases](https://github.com/farfarfun/funmirror/releases), as well as APT (`sudo apt install funmirror`) and Homebrew (`brew install farfarfun/packages/funmirror`).

## Usage

```bash
funmirror mirror \
  --src-platform github --dst-platform gitee \
  --src-org my-org --dst-org my-org \
  --src-token "$GITHUB_TOKEN" \
  --dst-token "$GITEE_TOKEN" \
  --dst-key-file ~/.ssh/gitee_deploy_key \
  --workers 8
```

Run `funmirror mirror --help` for the full option list, including `--incremental`, `--state-file`, `--detect-workers`, `--sync-releases`, `--release-limit`, and `--timeout`.

## Related

| | |
| --- | --- |
| [`funmirror-core`](https://crates.io/crates/funmirror-core) | Async Rust core library used by this CLI |
| [`funmirror` on PyPI](https://pypi.org/project/funmirror/) | Zero-dependency Python extension module (Python API only; no `funmirror` console script) |

MIT.
