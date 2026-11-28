# funmirror-core

Async repository and release mirroring engine across GitHub, Gitee, GitLab, and GitCode.

This crate is the shared implementation behind the [`funmirror`](https://crates.io/crates/funmirror)
native CLI binary and the [`funmirror`](https://pypi.org/project/funmirror/) Python extension package.

```toml
[dependencies]
funmirror-core = "0.1"
```

## Capabilities

- **Four platforms**: GitHub, Gitee, GitLab (including self-hosted endpoints), and GitCode.
- **Two-phase async concurrency**: high-fan-out read-only commit SHA detection (`--detect-workers`)
  followed by a throttled clone + push + release sync pool (`--workers`).
- **Incremental state persistence**: namespaced JSON state files (`<src-platform>/<src-org>::<dst-platform>/<dst-org>`)
  that update only on confirmed matches or successful pushes.
- **Gitee transport optimizations**: WAF-throttled REST requests plus parallel `git ls-remote`
  branch-head lookups (8 slots) with non-interactive SSH (`BatchMode=yes`, askpass stripped).
- **Release & asset mirroring**: GitHub -> Gitee release sync (oldest first, drafts skipped,
  streaming download/upload one asset at a time, size-diff re-upload with stale attachment removal).
- **Pure rustls TLS**: no OpenSSL dependency, compatible with static `musl` builds.

## Example

```rust,no_run
use funmirror_core::{mirror_org, MirrorConfig, PlatformKind};

#[tokio::main]
async fn main() -> funmirror_core::Result<()> {
    let mut cfg = MirrorConfig::new(
        PlatformKind::GitHub,
        PlatformKind::Gitee,
        "my-org",
        "my-org",
    );
    cfg.src_token = std::env::var("GITHUB_TOKEN").unwrap_or_default();
    cfg.dst_token = std::env::var("GITEE_TOKEN").unwrap_or_default();
    cfg.dst_key_file = "/path/to/gitee_deploy_key".to_string();

    let summary = mirror_org(&cfg).await?;
    println!("{}", summary.format_summary());
    Ok(())
}
```

## Versioning

`funmirror-core` follows an independent `0.x` library release line while the `funmirror` CLI
and PyPI package share the workspace version (`0.7.x`).

MIT.
