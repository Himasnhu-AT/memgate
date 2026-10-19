//! Command-line interface.

use std::ffi::OsString;
use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};

use crate::config::Overrides;
use crate::units::{parse_count, parse_secs, parse_size};

const LONG_ABOUT: &str = "\
Run commands without letting them exhaust the machine's memory.

Every memgate on the machine shares one queue: at most --slots guarded jobs run \
at once, a job starts only when enough memory is free, a job is killed when its \
process tree passes --max-gb, and when the machine runs low the newest job is \
killed first. No daemon is needed.

Sizes are in GB unless suffixed: 9, 2.5, 512M, 12G.";

const AFTER_HELP: &str = "\
Examples:
  memgate -- cargo build --release
  memgate run --max-gb 12 --jobs 2 -- cargo build --release --target universal-apple-darwin
  memgate run --exclusive -- cargo test --workspace
  memgate batch -j 2 commands.txt
  memgate status --json";

#[derive(Debug, Parser)]
#[command(
    name = "memgate",
    version,
    about = "Run commands without letting them exhaust the machine's memory",
    long_about = LONG_ABOUT,
    after_help = AFTER_HELP,
    arg_required_else_help = true
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// Run one command under the gate (`memgate -- CMD` is shorthand)
    Run(RunArgs),
    /// Run commands from a file (one per line, through `sh -c`), each under the gate
    Batch(BatchArgs),
    /// Show running and queued jobs, available memory and slots
    Status(StatusArgs),
}

#[derive(Debug, Clone, Default, Args)]
pub struct GuardArgs {
    /// Kill the job when its process tree's RSS passes SIZE [default: 3/8 of RAM]
    #[arg(long, value_name = "SIZE", value_parser = parse_size)]
    pub max_gb: Option<u64>,

    /// When available memory drops under SIZE, kill the newest job [default: 1/10 of RAM, at least 1G]
    #[arg(long, value_name = "SIZE", value_parser = parse_size)]
    pub floor_gb: Option<u64>,

    /// Start only when SIZE is available after other jobs' reservations [default: 1/4 of RAM]
    #[arg(long, value_name = "SIZE", value_parser = parse_size)]
    pub start_gb: Option<u64>,

    /// Memory this job claims while ramping up, so jobs started right after don't count on it [default: --start-gb]
    #[arg(long, value_name = "SIZE", value_parser = parse_size)]
    pub reserve_gb: Option<u64>,

    /// Guarded jobs allowed at once, machine-wide [default: 1 per 12G of RAM]
    #[arg(long, value_name = "N", value_parser = parse_count)]
    pub slots: Option<usize>,

    /// Run alone: wait for running jobs to finish and hold off others until done
    #[arg(long)]
    pub exclusive: bool,

    /// Re-queue the job up to N times if it is killed for machine memory pressure
    #[arg(long, value_name = "N", default_value_t = 0)]
    pub retry: u32,

    /// Set CARGO_BUILD_JOBS, even if already set [default: 1 per 4G of RAM, at most the CPU count, only if unset]
    #[arg(long, value_name = "N", value_parser = parse_count, conflicts_with = "no_env")]
    pub jobs: Option<usize>,

    /// Set RUST_TEST_THREADS and NEXTEST_TEST_THREADS, even if already set [default: 1 per 6G of RAM, only if unset]
    #[arg(long, value_name = "N", value_parser = parse_count, conflicts_with = "no_env")]
    pub test_threads: Option<usize>,

    /// Don't set CARGO_BUILD_JOBS, RUST_TEST_THREADS, NEXTEST_TEST_THREADS or CARGO_INCREMENTAL
    #[arg(long)]
    pub no_env: bool,

    /// Seconds a job's reservation counts after it starts [default: 60]
    #[arg(long, value_name = "SECS", value_parser = parse_secs)]
    pub ramp_secs: Option<f64>,

    /// Seconds between SIGTERM and SIGKILL when stopping a job [default: 5]
    #[arg(long, value_name = "SECS", value_parser = parse_secs)]
    pub grace_secs: Option<f64>,

    /// Print only errors and kill reasons
    #[arg(short, long)]
    pub quiet: bool,
}

impl GuardArgs {
    pub fn overrides(&self) -> Overrides {
        Overrides {
            max: self.max_gb,
            floor: self.floor_gb,
            start: self.start_gb,
            reserve: self.reserve_gb,
            slots: self.slots,
            ramp_secs: self.ramp_secs,
            grace_secs: self.grace_secs,
            jobs: self.jobs,
            test_threads: self.test_threads,
        }
    }
}

#[derive(Debug, Args)]
pub struct RunArgs {
    #[command(flatten)]
    pub guard: GuardArgs,

    /// The command and its arguments. memgate's own options go before it.
    #[arg(value_name = "CMD", required = true, trailing_var_arg = true)]
    pub cmd: Vec<OsString>,
}

#[derive(Debug, Args)]
pub struct BatchArgs {
    #[command(flatten)]
    pub guard: GuardArgs,

    /// Run up to N commands at once (each still needs a free slot) [default: --slots]
    #[arg(short = 'j', long = "parallel", value_name = "N", value_parser = parse_count)]
    pub parallel: Option<usize>,

    /// Run one command at a time, in order (same as -j 1)
    #[arg(long, conflicts_with = "parallel")]
    pub seq: bool,

    /// Run every command even after one fails (default: start no new ones)
    #[arg(short = 'k', long)]
    pub keep_going: bool,

    /// File with one command per line; `-` or nothing reads stdin. Blank lines and `#` comments are skipped.
    #[arg(value_name = "FILE")]
    pub file: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct StatusArgs {
    /// Print JSON instead of text
    #[arg(long)]
    pub json: bool,
}

/// Turns the shorthand `memgate [OPTS] -- CMD` into `memgate run [OPTS] -- CMD`.
pub fn normalize(mut args: Vec<OsString>) -> Vec<OsString> {
    const KEEP: &[&str] = &[
        "run",
        "batch",
        "status",
        "help",
        "-h",
        "--help",
        "-V",
        "--version",
    ];
    if let Some(first) = args.get(1) {
        if !KEEP.iter().any(|k| first == *k) {
            args.insert(1, OsString::from("run"));
        }
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::units::{GIB, MIB};

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        let v: Vec<OsString> = args.iter().map(OsString::from).collect();
        Cli::try_parse_from(normalize(v))
    }

    fn run(args: &[&str]) -> RunArgs {
        match parse(args).unwrap().command {
            Cmd::Run(r) => r,
            other => panic!("expected run, got {other:?}"),
        }
    }

    #[test]
    fn run_with_options_and_command() {
        let r = run(&[
            "memgate",
            "run",
            "--max-gb",
            "12",
            "--floor-gb",
            "512M",
            "--exclusive",
            "--retry",
            "2",
            "--",
            "cargo",
            "build",
            "--release",
        ]);
        assert_eq!(r.guard.max_gb, Some(12 * GIB));
        assert_eq!(r.guard.floor_gb, Some(512 * MIB));
        assert!(r.guard.exclusive);
        assert_eq!(r.guard.retry, 2);
        assert_eq!(r.cmd, vec!["cargo", "build", "--release"]);
    }

    #[test]
    fn command_flags_belong_to_the_command() {
        let r = run(&[
            "memgate", "run", "-q", "cargo", "test", "--max-gb", "1", "-q",
        ]);
        assert!(r.guard.quiet);
        assert_eq!(r.guard.max_gb, None);
        assert_eq!(r.cmd, vec!["cargo", "test", "--max-gb", "1", "-q"]);
    }

    #[test]
    fn shorthand_without_run() {
        assert_eq!(
            run(&["memgate", "--", "make", "-j8"]).cmd,
            vec!["make", "-j8"]
        );
        let r = run(&["memgate", "--slots", "1", "--", "true"]);
        assert_eq!(r.guard.slots, Some(1));
        assert_eq!(run(&["memgate", "ls", "-l"]).cmd, vec!["ls", "-l"]);
    }

    #[test]
    fn errors() {
        assert!(parse(&["memgate", "run"]).is_err(), "needs a command");
        assert!(parse(&["memgate", "run", "--slots", "0", "--", "x"]).is_err());
        assert!(parse(&["memgate", "run", "--max-gb", "lots", "--", "x"]).is_err());
        assert!(parse(&["memgate", "run", "--no-env", "--jobs", "2", "--", "x"]).is_err());
        assert!(parse(&["memgate", "batch", "--seq", "-j", "2"]).is_err());
        assert!(parse(&["memgate"]).is_err(), "prints help");
    }

    #[test]
    fn batch_and_status() {
        match parse(&[
            "memgate", "batch", "-j", "3", "-k", "--max-gb", "4", "list.txt",
        ])
        .unwrap()
        .command
        {
            Cmd::Batch(b) => {
                assert_eq!(b.parallel, Some(3));
                assert!(b.keep_going && !b.seq);
                assert_eq!(b.guard.max_gb, Some(4 * GIB));
                assert_eq!(b.file, Some(PathBuf::from("list.txt")));
            }
            other => panic!("{other:?}"),
        }
        match parse(&["memgate", "batch", "--seq"]).unwrap().command {
            Cmd::Batch(b) => assert!(b.seq && b.file.is_none()),
            other => panic!("{other:?}"),
        }
        match parse(&["memgate", "status", "--json"]).unwrap().command {
            Cmd::Status(s) => assert!(s.json),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn help_and_version_are_not_commands() {
        let e = parse(&["memgate", "--version"]).unwrap_err();
        assert_eq!(e.kind(), clap::error::ErrorKind::DisplayVersion);
        let e = parse(&["memgate", "--help"]).unwrap_err();
        assert_eq!(e.kind(), clap::error::ErrorKind::DisplayHelp);
    }
}
