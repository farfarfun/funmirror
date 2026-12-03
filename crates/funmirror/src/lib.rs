//! Native CLI for `funmirror`.

use std::ffi::OsString;
use std::path::PathBuf;

use clap::{ArgAction, Args, Parser, Subcommand, ValueEnum};
use funmirror_core::{
    append_github_output, append_github_step_summary, mirror_org_blocking, MirrorConfig,
    PlatformKind,
};
use log::{error, info};

#[derive(Debug, Clone, Copy, ValueEnum)]
#[value(rename_all = "lowercase")]
pub enum CliPlatform {
    Github,
    Gitee,
    Gitlab,
    Gitcode,
    Cnb,
    Codeup,
}

impl From<CliPlatform> for PlatformKind {
    fn from(value: CliPlatform) -> Self {
        match value {
            CliPlatform::Github => PlatformKind::GitHub,
            CliPlatform::Gitee => PlatformKind::Gitee,
            CliPlatform::Gitlab => PlatformKind::GitLab,
            CliPlatform::Gitcode => PlatformKind::GitCode,
            CliPlatform::Cnb => PlatformKind::Cnb,
            CliPlatform::Codeup => PlatformKind::Codeup,
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "funmirror",
    version,
    about = "Mirror repos between two hosting platforms"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Mirror a source org's repos to a destination org
    Mirror(MirrorArgs),
}

#[derive(Debug, Args)]
pub struct MirrorArgs {
    #[arg(long = "src-platform", value_enum)]
    pub src_platform: CliPlatform,

    #[arg(long = "dst-platform", value_enum)]
    pub dst_platform: CliPlatform,

    #[arg(long = "src-org")]
    pub src_org: String,

    #[arg(long = "dst-org")]
    pub dst_org: String,

    #[arg(long = "src-token", default_value = "")]
    pub src_token: String,

    #[arg(long = "dst-token", default_value = "")]
    pub dst_token: String,

    /// SSH key file, only required for gitee
    #[arg(long = "src-key-file", default_value = "")]
    pub src_key_file: String,

    /// SSH key file, only required for gitee
    #[arg(long = "dst-key-file", default_value = "")]
    pub dst_key_file: String,

    /// Self-hosted endpoint, only used for gitlab
    #[arg(long = "src-endpoint", default_value = "")]
    pub src_endpoint: String,

    /// Self-hosted endpoint, only used for gitlab
    #[arg(long = "dst-endpoint", default_value = "")]
    pub dst_endpoint: String,

    /// Comma-separated repo names; empty means all repos
    #[arg(long = "repo-names", default_value = "")]
    pub repo_names: String,

    /// Concurrency for the clone+push sync phase
    #[arg(long = "workers", default_value_t = 8)]
    pub workers: usize,

    /// Concurrency for the read-only commit-id detection phase; defaults to max(workers*4, 16)
    #[arg(long = "detect-workers")]
    pub detect_workers: Option<usize>,

    /// Force-push refs to destination (default: enabled)
    #[arg(long = "force", action = ArgAction::SetTrue, overrides_with = "no_force")]
    pub force: bool,

    /// Disable force-push
    #[arg(long = "no-force", action = ArgAction::SetTrue, overrides_with = "force")]
    pub no_force: bool,

    /// Path to a JSON file that stores confirmed repository sync state
    #[arg(long = "state-file", default_value = "")]
    pub state_file: String,

    /// Skip destination checks when the source sha matches --state-file
    #[arg(long = "incremental", action = ArgAction::SetTrue)]
    pub incremental: bool,

    /// Also mirror releases and their attached files
    #[arg(
        long = "sync-releases",
        action = ArgAction::SetTrue,
        overrides_with = "no_sync_releases"
    )]
    pub sync_releases: bool,

    /// Do not mirror releases (default)
    #[arg(
        long = "no-sync-releases",
        action = ArgAction::SetTrue,
        overrides_with = "sync_releases"
    )]
    pub no_sync_releases: bool,

    /// Only mirror the N most recent releases per repo; 0 means all
    #[arg(long = "release-limit", default_value_t = 0)]
    pub release_limit: usize,

    /// Delete stale destination releases outside the mirrored set (when destination supports it, e.g. CNB)
    #[arg(long = "prune-releases", action = ArgAction::SetTrue)]
    pub prune_releases: bool,

    /// HTTP API timeout in seconds
    #[arg(long = "timeout", default_value_t = 30)]
    pub timeout: u64,
}

impl MirrorArgs {
    /// Convert parsed CLI arguments into a [`MirrorConfig`].
    pub fn into_config(self) -> MirrorConfig {
        let repo_names = self
            .repo_names
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();

        let state_file = if self.state_file.is_empty() {
            None
        } else {
            Some(PathBuf::from(self.state_file))
        };

        let mut cfg = MirrorConfig::new(
            self.src_platform.into(),
            self.dst_platform.into(),
            self.src_org,
            self.dst_org,
        );
        cfg.src_token = self.src_token;
        cfg.dst_token = self.dst_token;
        cfg.src_key_file = self.src_key_file;
        cfg.dst_key_file = self.dst_key_file;
        cfg.src_endpoint = self.src_endpoint;
        cfg.dst_endpoint = self.dst_endpoint;
        cfg.repo_names = repo_names;
        cfg.workers = self.workers;
        cfg.detect_workers = self.detect_workers;
        cfg.force = !self.no_force;
        cfg.state_file = state_file;
        cfg.incremental = self.incremental;
        cfg.sync_releases = self.sync_releases && !self.no_sync_releases;
        cfg.release_limit = self.release_limit;
        cfg.prune_releases = self.prune_releases;
        cfg.timeout_secs = self.timeout;
        cfg
    }
}

fn init_logging() {
    let _ = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .format_target(false)
        .try_init();
}

/// Entry point accepting `std::env::args_os()` and returning a POSIX exit code.
pub fn run<I, T>(args: I) -> i32
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    init_logging();

    let cli = match Cli::try_parse_from(args) {
        Ok(cli) => cli,
        Err(err) => {
            let code = err.exit_code();
            let _ = err.print();
            return code;
        }
    };

    match cli.command {
        Commands::Mirror(mirror_args) => execute_mirror(mirror_args.into_config()),
    }
}

fn execute_mirror(config: MirrorConfig) -> i32 {
    let summary = match mirror_org_blocking(&config) {
        Ok(s) => s,
        Err(err) => {
            error!("funmirror failed: {err}");
            eprintln!("error: {err}");
            return 1;
        }
    };

    let summary_line = summary.format_summary();
    info!("{summary_line}");
    println!("{summary_line}");

    if let Ok(path) = std::env::var("GITHUB_STEP_SUMMARY") {
        if !path.is_empty() {
            if let Err(err) = append_github_step_summary(std::path::Path::new(&path), &summary) {
                error!("failed to write GITHUB_STEP_SUMMARY: {err}");
            }
        }
    }

    if let Ok(path) = std::env::var("GITHUB_OUTPUT") {
        if !path.is_empty() {
            if let Err(err) = append_github_output(std::path::Path::new(&path), &summary) {
                error!("failed to write GITHUB_OUTPUT: {err}");
            }
        }
    }

    if !summary.failed.is_empty() {
        error!("Failed: {}", summary.failed.join(", "));
        return 1;
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_mirror_flags_and_defaults() {
        let cli = Cli::try_parse_from([
            "funmirror",
            "mirror",
            "--src-platform",
            "github",
            "--dst-platform",
            "gitee",
            "--src-org",
            "source",
            "--dst-org",
            "destination",
            "--src-token",
            "source-token",
            "--dst-token",
            "destination-token",
            "--src-key-file",
            "source-key",
            "--dst-key-file",
            "destination-key",
            "--src-endpoint",
            "https://source.example",
            "--dst-endpoint",
            "https://destination.example",
            "--repo-names",
            "one, two, ",
            "--workers",
            "2",
            "--detect-workers",
            "4",
            "--no-force",
            "--state-file",
            "state.json",
            "--incremental",
            "--sync-releases",
            "--release-limit",
            "5",
            "--prune-releases",
            "--timeout",
            "45",
        ])
        .unwrap();

        let Commands::Mirror(args) = cli.command;
        let cfg = args.into_config();
        assert_eq!(cfg.src_platform, PlatformKind::GitHub);
        assert_eq!(cfg.dst_platform, PlatformKind::Gitee);
        assert_eq!(cfg.src_org, "source");
        assert_eq!(cfg.dst_org, "destination");
        assert_eq!(cfg.src_token, "source-token");
        assert_eq!(cfg.dst_token, "destination-token");
        assert_eq!(cfg.src_key_file, "source-key");
        assert_eq!(cfg.dst_key_file, "destination-key");
        assert_eq!(cfg.src_endpoint, "https://source.example");
        assert_eq!(cfg.dst_endpoint, "https://destination.example");
        assert_eq!(cfg.repo_names, vec!["one", "two"]);
        assert_eq!(cfg.workers, 2);
        assert_eq!(cfg.detect_workers, Some(4));
        assert!(!cfg.force);
        assert_eq!(cfg.state_file, Some(PathBuf::from("state.json")));
        assert!(cfg.incremental);
        assert!(cfg.sync_releases);
        assert_eq!(cfg.release_limit, 5);
        assert!(cfg.prune_releases);
        assert_eq!(cfg.timeout_secs, 45);
    }

    #[test]
    fn defaults_force_true_and_workers_eight() {
        let cli = Cli::try_parse_from([
            "funmirror",
            "mirror",
            "--src-platform",
            "github",
            "--dst-platform",
            "gitlab",
            "--src-org",
            "a",
            "--dst-org",
            "b",
        ])
        .unwrap();
        let Commands::Mirror(args) = cli.command;
        let cfg = args.into_config();
        assert!(cfg.force);
        assert_eq!(cfg.workers, 8);
        assert!(!cfg.incremental);
        assert!(!cfg.sync_releases);
        assert_eq!(cfg.release_limit, 0);
        assert!(!cfg.prune_releases);
        assert_eq!(cfg.timeout_secs, 30);
    }

    #[test]
    fn parses_cnb_platform() {
        let cli = Cli::try_parse_from([
            "funmirror",
            "mirror",
            "--src-platform",
            "github",
            "--dst-platform",
            "cnb",
            "--src-org",
            "farfarfun",
            "--dst-org",
            "farfarfun",
            "--sync-releases",
            "--release-limit",
            "5",
            "--prune-releases",
        ])
        .unwrap();
        let Commands::Mirror(args) = cli.command;
        let cfg = args.into_config();
        assert_eq!(cfg.dst_platform, PlatformKind::Cnb);
        assert!(cfg.sync_releases);
        assert_eq!(cfg.release_limit, 5);
        assert!(cfg.prune_releases);
    }

    #[test]
    fn parses_codeup_platform() {
        let cli = Cli::try_parse_from([
            "funmirror",
            "mirror",
            "--src-platform",
            "github",
            "--dst-platform",
            "codeup",
            "--src-org",
            "farfarfun",
            "--dst-org",
            "farfarfun",
            "--dst-endpoint",
            "farfarfun-cn-hangzhou.devops.aliyuncs.com",
            "--dst-token",
            "myuser:pt-secret",
        ])
        .unwrap();
        let Commands::Mirror(args) = cli.command;
        let cfg = args.into_config();
        assert_eq!(cfg.dst_platform, PlatformKind::Codeup);
        assert_eq!(
            cfg.dst_endpoint,
            "farfarfun-cn-hangzhou.devops.aliyuncs.com"
        );
    }

    #[test]
    fn rejects_unknown_platform_with_exit_code_2() {
        let code = run([
            "funmirror",
            "mirror",
            "--src-platform",
            "bitbucket",
            "--dst-platform",
            "gitee",
            "--src-org",
            "a",
            "--dst-org",
            "b",
        ]);
        assert_eq!(code, 2);
    }
}
