//! Command-line interface.

use std::ffi::OsString;
use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};
use clap_complete::Shell;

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
  memgate run --max-gb 12 --jobs 2 -- cargo build --release
  memgate run --profile release -- cargo build --release
  memgate run --exclusive -- cargo test --workspace
  memgate batch -j 2 commands.txt
  memgate status --json
  memgate config init && memgate config show

Exit codes:
  N      the command's own exit code
  137    memgate killed the command (over --max-gb, past --max-secs, or the machine fell under --floor-gb)
  128+N  stopped by signal N (130 for Ctrl-C), while queued or running
  127    the command was not found; 126: it could not be run
  2      usage or configuration error
  1      memgate itself failed (e.g. the state directory is unusable);
         `batch`: a command failed or was not run";

const RUN_AFTER_HELP: &str = "\
Examples:
  memgate run -- cargo test --workspace
  memgate run --max-gb 12 --jobs 2 -- cargo build --release
  memgate run --exclusive --retry 2 -- cargo bench
  memgate run --gpu --max-secs 1800 -- cargo run --release --bin gpu_bench
  memgate -- make -j8                     (shorthand for `memgate run -- ...`)

Exit code: the command's own, 137 if memgate killed it, 128+N after signal N,
127/126 if it could not be started, 2 for usage or configuration errors.";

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
    #[command(after_help = RUN_AFTER_HELP)]
    Run(RunArgs),
    /// Run commands from a file (one per line, through `sh -c`), each under the gate
    #[command(after_help = "\
Examples:
  memgate batch -j 2 jobs.txt
  memgate batch --seq --keep-going jobs.txt
  printf 'cargo build\\ncargo test\\n' | memgate batch -

Exit code: 0 if every command succeeded, 1 if any failed or was not run,
128+N after signal N, 2 for usage or configuration errors.")]
    Batch(BatchArgs),
    /// Show running and queued jobs, available memory and slots
    Status(StatusArgs),
    /// Create, show and check the config file
    Config(ConfigArgs),
    /// Print a shell completion script
    #[command(after_help = "\
Examples:
  memgate completions bash > ~/.local/share/bash-completion/completions/memgate
  memgate completions zsh > \"${fpath[1]}/_memgate\"
  memgate completions fish > ~/.config/fish/completions/memgate.fish")]
    Completions(CompletionsArgs),
}

/// Options that are settings: they can also come from MEMGATE_* variables,
/// a config profile, or the config file.
#[derive(Debug, Clone, Default, Args)]
pub struct SettingsArgs {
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

    /// Re-queue the job up to N times if it is killed for machine memory pressure [default: 0]
    #[arg(long, value_name = "N")]
    pub retry: Option<u32>,

    /// This job uses the GPU: it takes one of the machine-wide GPU slots (see --gpu-slots) as well as a normal slot [env: MEMGATE_GPU]
    #[arg(long)]
    pub gpu: bool,

    /// GPU jobs allowed at once, machine-wide [default: 1]
    #[arg(long, value_name = "N", value_parser = parse_count)]
    pub gpu_slots: Option<usize>,

    /// Kill the job after it has run SECS seconds (wall clock); 0 = no limit [default: none]
    #[arg(long, value_name = "SECS", value_parser = parse_secs)]
    pub max_secs: Option<f64>,

    /// Turn the hang gate off for this job (kernel GPU-leak watcher, stall detector, GPU growth guard) [default: on for macOS]
    #[arg(long)]
    pub no_hang_gate: bool,

    /// Hang gate: a monitor tick this many seconds late means the machine is hanging and the job is killed; 0 = off [default: 3]
    #[arg(long, value_name = "SECS", value_parser = parse_secs)]
    pub stall_secs: Option<f64>,

    /// Hang gate: kill the job when the kernel reports a GPU resource leak of at least N in its tree [default: 400000]
    #[arg(long, value_name = "N", value_parser = parse_count)]
    pub gpu_leak_count: Option<usize>,

    /// Hang gate: kill a --gpu job whose memory grows by more than SIZE within --gpu-growth-secs; 0 = off [default: 2]
    #[arg(long, value_name = "SIZE", value_parser = parse_size)]
    pub gpu_growth_gb: Option<u64>,

    /// Hang gate: the window for --gpu-growth-gb [default: 10]
    #[arg(long, value_name = "SECS", value_parser = parse_secs)]
    pub gpu_growth_secs: Option<f64>,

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

    /// Use the config file's [profile.NAME] settings [env: MEMGATE_PROFILE]
    #[arg(long, value_name = "NAME")]
    pub profile: Option<String>,
}

impl SettingsArgs {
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
            env: self.no_env.then_some(false),
            retry: self.retry,
            gpu: self.gpu.then_some(true),
            gpu_slots: self.gpu_slots,
            max_secs: self.max_secs,
            hang_gate: self.no_hang_gate.then_some(false),
            stall_secs: self.stall_secs,
            gpu_leak_count: self.gpu_leak_count,
            gpu_growth: self.gpu_growth_gb,
            gpu_growth_secs: self.gpu_growth_secs,
        }
    }
}

#[derive(Debug, Clone, Default, Args)]
pub struct GuardArgs {
    #[command(flatten)]
    pub settings: SettingsArgs,

    /// Run alone: wait for running jobs to finish and hold off others until done
    #[arg(long)]
    pub exclusive: bool,

    /// Print only errors and kill reasons
    #[arg(short, long)]
    pub quiet: bool,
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

#[derive(Debug, Args)]
pub struct ConfigArgs {
    #[command(subcommand)]
    pub command: ConfigCmd,
}

// Built once per process from the command line; boxing buys nothing.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Subcommand)]
pub enum ConfigCmd {
    /// Write a commented config file with this machine's defaults
    Init {
        /// Replace an existing file
        #[arg(long)]
        force: bool,
    },
    /// Show the effective settings and where each one comes from
    #[command(after_help = "\
Sources, highest first: flag, env (MEMGATE_*), profile, file, default.

Examples:
  memgate config show
  memgate config show --profile release
  MEMGATE_SLOTS=1 memgate config show --json")]
    Show {
        #[command(flatten)]
        settings: SettingsArgs,
        /// Print JSON instead of text
        #[arg(long)]
        json: bool,
    },
    /// Print the config file's path
    Path,
    /// Check a config file (default: the one in use) for errors
    Check {
        /// The file to check
        #[arg(value_name = "FILE")]
        file: Option<PathBuf>,
    },
}

#[derive(Debug, Args)]
pub struct CompletionsArgs {
    /// The shell to generate completions for
    #[arg(value_name = "SHELL")]
    pub shell: Shell,
}

/// Turns the shorthand `memgate [OPTS] -- CMD` into `memgate run [OPTS] -- CMD`.
pub fn normalize(mut args: Vec<OsString>) -> Vec<OsString> {
    const KEEP: &[&str] = &[
        "run",
        "batch",
        "status",
        "config",
        "completions",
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
    use clap::CommandFactory;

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
    fn cli_definition_is_consistent() {
        Cli::command().debug_assert();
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
            "--profile",
            "release",
            "--",
            "cargo",
            "build",
            "--release",
        ]);
        let s = &r.guard.settings;
        assert_eq!(s.max_gb, Some(12 * GIB));
        assert_eq!(s.floor_gb, Some(512 * MIB));
        assert!(r.guard.exclusive);
        assert_eq!(s.retry, Some(2));
        assert_eq!(s.profile.as_deref(), Some("release"));
        assert_eq!(r.cmd, vec!["cargo", "build", "--release"]);
        let o = s.overrides();
        assert_eq!(o.max, Some(12 * GIB));
        assert_eq!(o.env, None);
        assert_eq!(
            run(&["memgate", "--no-env", "x"])
                .guard
                .settings
                .overrides()
                .env,
            Some(false)
        );
    }

    #[test]
    fn gpu_and_time_limit_flags() {
        let r = run(&[
            "memgate",
            "run",
            "--gpu",
            "--gpu-slots",
            "2",
            "--max-secs",
            "90",
            "--",
            "x",
        ]);
        let o = r.guard.settings.overrides();
        assert_eq!(o.gpu, Some(true));
        assert_eq!(o.gpu_slots, Some(2));
        assert_eq!(o.max_secs, Some(90.0));
        let o = run(&["memgate", "x"]).guard.settings.overrides();
        assert_eq!(
            o.gpu, None,
            "unset leaves the environment and config in charge"
        );
        assert!(parse(&["memgate", "run", "--gpu-slots", "0", "--", "x"]).is_err());
        assert!(parse(&["memgate", "run", "--max-secs", "soon", "--", "x"]).is_err());
    }

    #[test]
    fn hang_gate_flags() {
        let r = run(&[
            "memgate",
            "run",
            "--no-hang-gate",
            "--stall-secs",
            "2",
            "--gpu-leak-count",
            "5000",
            "--gpu-growth-gb",
            "1.5G",
            "--gpu-growth-secs",
            "4",
            "--",
            "x",
        ]);
        let o = r.guard.settings.overrides();
        assert_eq!(o.hang_gate, Some(false));
        assert_eq!(o.stall_secs, Some(2.0));
        assert_eq!(o.gpu_leak_count, Some(5000));
        assert_eq!(o.gpu_growth, Some(3 << 29));
        assert_eq!(o.gpu_growth_secs, Some(4.0));
        let o = run(&["memgate", "x"]).guard.settings.overrides();
        assert_eq!(o.hang_gate, None, "unset leaves the default in charge");
        assert!(parse(&["memgate", "run", "--gpu-leak-count", "0", "--", "x"]).is_err());
    }

    #[test]
    fn command_flags_belong_to_the_command() {
        let r = run(&[
            "memgate", "run", "-q", "cargo", "test", "--max-gb", "1", "-q",
        ]);
        assert!(r.guard.quiet);
        assert_eq!(r.guard.settings.max_gb, None);
        assert_eq!(r.cmd, vec!["cargo", "test", "--max-gb", "1", "-q"]);
    }

    #[test]
    fn shorthand_without_run() {
        assert_eq!(
            run(&["memgate", "--", "make", "-j8"]).cmd,
            vec!["make", "-j8"]
        );
        let r = run(&["memgate", "--slots", "1", "--", "true"]);
        assert_eq!(r.guard.settings.slots, Some(1));
        assert_eq!(run(&["memgate", "ls", "-l"]).cmd, vec!["ls", "-l"]);
    }

    #[test]
    fn errors() {
        assert!(parse(&["memgate", "run"]).is_err(), "needs a command");
        assert!(parse(&["memgate", "run", "--slots", "0", "--", "x"]).is_err());
        assert!(parse(&["memgate", "run", "--max-gb", "lots", "--", "x"]).is_err());
        assert!(parse(&["memgate", "run", "--no-env", "--jobs", "2", "--", "x"]).is_err());
        assert!(parse(&["memgate", "batch", "--seq", "-j", "2"]).is_err());
        assert!(parse(&["memgate", "completions", "tcsh"]).is_err());
        assert!(parse(&["memgate", "config"]).is_err());
        assert!(parse(&["memgate"]).is_err(), "prints help");
    }

    #[test]
    fn batch_status_config_completions() {
        match parse(&[
            "memgate", "batch", "-j", "3", "-k", "--max-gb", "4", "list.txt",
        ])
        .unwrap()
        .command
        {
            Cmd::Batch(b) => {
                assert_eq!(b.parallel, Some(3));
                assert!(b.keep_going && !b.seq);
                assert_eq!(b.guard.settings.max_gb, Some(4 * GIB));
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
        match parse(&["memgate", "config", "init", "--force"])
            .unwrap()
            .command
        {
            Cmd::Config(c) => assert!(matches!(c.command, ConfigCmd::Init { force: true })),
            other => panic!("{other:?}"),
        }
        match parse(&[
            "memgate",
            "config",
            "show",
            "--profile",
            "x",
            "--slots",
            "3",
        ])
        .unwrap()
        .command
        {
            Cmd::Config(ConfigArgs {
                command: ConfigCmd::Show { settings, json },
            }) => {
                assert_eq!(settings.profile.as_deref(), Some("x"));
                assert_eq!(settings.slots, Some(3));
                assert!(!json);
            }
            other => panic!("{other:?}"),
        }
        match parse(&["memgate", "completions", "zsh"]).unwrap().command {
            Cmd::Completions(c) => assert_eq!(c.shell, Shell::Zsh),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn help_and_version_are_not_commands() {
        let e = parse(&["memgate", "--version"]).unwrap_err();
        assert_eq!(e.kind(), clap::error::ErrorKind::DisplayVersion);
        let e = parse(&["memgate", "--help"]).unwrap_err();
        assert_eq!(e.kind(), clap::error::ErrorKind::DisplayHelp);
        assert!(e.to_string().contains("Exit codes:"));
    }
}
