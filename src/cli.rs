//! Command-line interface.

use std::ffi::OsString;
use std::path::PathBuf;

use clap::builder::styling::{AnsiColor, Styles};
use clap::{Args, Parser, Subcommand};
use clap_complete::Shell;

use crate::config::Overrides;
use crate::ledger::Class;
use crate::units::{parse_count, parse_secs, parse_size};

const STYLES: Styles = Styles::styled()
    .header(AnsiColor::BrightWhite.on_default().bold())
    .usage(AnsiColor::BrightWhite.on_default().bold())
    .literal(AnsiColor::Cyan.on_default())
    .placeholder(AnsiColor::BrightBlack.on_default())
    .valid(AnsiColor::Green.on_default())
    .invalid(AnsiColor::Yellow.on_default())
    .error(AnsiColor::Red.on_default().bold());

const LONG_ABOUT: &str = "\
Run heavy commands without running out of memory.

Put memgate in front of a build, a test run or anything else that needs a lot
of memory. Every memgate on this machine shares one queue:

  1. Your command waits until a slot and enough memory are free.
  2. It runs as usual, with its own output and exit code.
  3. It is killed if it passes its memory cap. If the whole machine runs low,
     the newest light job is killed first.

Jobs are light (builds, tests: 4 GB) unless you pass --heavy (training, huge
links). Light jobs run several at once and don't wait for heavy ones.

AI agents and scripts: read `memgate guide` first.

There is no daemon to start.";

const AFTER_HELP: &str = "\
Examples:
  memgate -- cargo build               Any command: pnpm build, npm test, make
  memgate run --heavy -- ./train.sh    A job that needs more than 4 GB
  memgate status                       Watch running and waiting jobs

AI agents and scripts:    memgate guide
Limits and other options: memgate run -h
How it works, exit codes: memgate --help";

const AFTER_LONG_HELP: &str = "\
Examples:
  memgate -- cargo build                   Build once a slot and memory are free
  memgate -- pnpm build                    The same for pnpm, npm, make, go, pytest ...
  memgate run --heavy -- ./train.sh        A job that needs more than 4 GB
  memgate run --max-gb 16 -- ./train.sh    The same, killed at 16 GB
  memgate run --exclusive -- cargo bench   Run with no other job beside it
  memgate run --profile release -- make    Use [profile.release] from the config file
  memgate batch -j 2 commands.txt          Run a list of commands, two at a time
  memgate status                           Watch running and waiting jobs, with logs
  memgate status --once                    Print that once and exit
  memgate config init                      Write a config file to edit

Exit codes:
  N      the command's own exit code
  137    memgate killed the command: memory cap, low memory, time limit or hang
  128+N  stopped by signal N (130 is Ctrl-C), while waiting or running
  127    the command was not found
  126    the command could not be run
  2      wrong usage or a config error
  1      memgate itself failed; for `batch`, a command failed or was not run";

const RUN_AFTER_HELP: &str = "\
Sizes are in GB unless they have a unit: 9, 2.5, 512M, 12G.

Examples:
  memgate run --heavy --jobs 2 -- cargo build --release
  memgate run --heavy --max-gb 16 -- python train.py
  memgate run --exclusive --retry 2 -- cargo bench
  memgate run --gpu --max-secs 1800 -- cargo run --release --bin gpu_bench

Defaults for every job go in the config file: memgate config show
Exit codes: memgate --help";

const MEMORY: &str = "Memory";
const QUEUE: &str = "Queue";
const TIME: &str = "Time";
const CARGO: &str = "Build tools";
const GPU: &str = "GPU and hang protection";

#[derive(Debug, Parser)]
#[command(
    name = "memgate",
    version,
    about = "Run heavy commands without running out of memory",
    long_about = LONG_ABOUT,
    after_help = AFTER_HELP,
    after_long_help = AFTER_LONG_HELP,
    override_usage = "memgate [OPTIONS] -- <CMD>...\n       memgate <COMMAND>",
    styles = STYLES,
    arg_required_else_help = true
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// Run a command (`memgate -- CMD` is the short form)
    #[command(after_help = RUN_AFTER_HELP)]
    Run(RunArgs),
    /// Run a list of commands from a file, one per line
    #[command(after_help = "\
Examples:
  memgate batch -j 2 jobs.txt
  memgate batch --seq --keep-going jobs.txt
  printf 'cargo build\\ncargo test\\n' | memgate batch -

Exit code: 0 if every command succeeded, 1 if any failed or was not run,
128+N after signal N, 2 for usage or configuration errors.")]
    Batch(BatchArgs),
    /// Show what is running, what is waiting, and why (live)
    #[command(after_help = "\
In a terminal, status updates until you press q:
  up/down  choose a job
  enter    show its log (up/down scroll, tab switches files, esc goes back)

Logs come from the file a job's output goes to. Output that goes to a
terminal or a pipe is not kept, so it can't be shown.")]
    Status(StatusArgs),
    /// Show, create or check the settings
    Config(ConfigArgs),
    /// Print the rules and limits, for AI agents and scripts
    Guide,
    /// Print a shell completion script
    #[command(after_help = "\
Examples:
  memgate completions bash > ~/.local/share/bash-completion/completions/memgate
  memgate completions zsh > \"${fpath[1]}/_memgate\"
  memgate completions fish > ~/.config/fish/completions/memgate.fish")]
    Completions(CompletionsArgs),
}

/// Options that are settings: they can also come from MEMGATE_* variables,
/// a config profile, or the config file. The first paragraph of each is the
/// `-h` line; keep it short.
#[derive(Debug, Clone, Default, Args)]
pub struct SettingsArgs {
    /// Use the settings in [profile.NAME] of the config file
    ///
    /// [env: MEMGATE_PROFILE]
    #[arg(long, value_name = "NAME")]
    pub profile: Option<String>,

    /// Heavy job: large memory cap, few at a time [default cap: 1/2 of RAM]
    ///
    /// For training runs, huge links and anything else over the light limit. Heavy jobs have
    /// their own queue; --heavy-slots of them run at once. --gpu, or a --max-gb over the light
    /// limit, makes a job heavy too. [env: MEMGATE_CLASS=heavy]
    #[arg(long, conflicts_with = "light", help_heading = QUEUE)]
    pub heavy: bool,

    /// Light job: small memory cap, several at a time [this is the default]
    ///
    /// Only needed to keep a job light that has --gpu or a large --max-gb.
    #[arg(long, help_heading = QUEUE)]
    pub light: bool,

    /// Kill the job if it uses more than SIZE [default: 4, heavy: 1/2 of RAM]
    ///
    /// Counts the command and every process it started. More than the light limit
    /// (light_max_gb in the config file) makes the job heavy.
    #[arg(long, value_name = "SIZE", value_parser = parse_size, help_heading = MEMORY)]
    pub max_gb: Option<u64>,

    /// Wait until SIZE is free [default: floor + 2, heavy: 1/4 of RAM]
    ///
    /// Memory reserved by jobs that just started does not count as free.
    #[arg(long, value_name = "SIZE", value_parser = parse_size, help_heading = MEMORY)]
    pub start_gb: Option<u64>,

    /// Kill the newest job under SIZE free [default: 1/10 of RAM]
    ///
    /// Light jobs go first. The default is never less than 1G.
    #[arg(long, value_name = "SIZE", value_parser = parse_size, help_heading = MEMORY)]
    pub floor_gb: Option<u64>,

    /// Memory to reserve while it warms up [default: 2, heavy: --start-gb]
    ///
    /// Keeps jobs that start right after this one from counting on memory it is about to use.
    #[arg(long, value_name = "SIZE", value_parser = parse_size, help_heading = MEMORY)]
    pub reserve_gb: Option<u64>,

    /// How long that reservation lasts [default: 60]
    #[arg(long, value_name = "SECS", value_parser = parse_secs, help_heading = MEMORY)]
    pub ramp_secs: Option<f64>,

    /// Jobs allowed at once on this machine [default: 1 per 6G of RAM]
    ///
    /// Set it in the config file so that every caller agrees.
    #[arg(long, value_name = "N", value_parser = parse_count, help_heading = QUEUE)]
    pub slots: Option<usize>,

    /// Of those, heavy jobs allowed at once [default: 1]
    #[arg(long, value_name = "N", value_parser = parse_count, help_heading = QUEUE)]
    pub heavy_slots: Option<usize>,

    /// Queue again, up to N times, after a low-memory kill [default: 0]
    #[arg(long, value_name = "N", help_heading = QUEUE)]
    pub retry: Option<u32>,

    /// Kill the job after SECS seconds; 0 = no limit [default: 0]
    #[arg(long, value_name = "SECS", value_parser = parse_secs, help_heading = TIME)]
    pub max_secs: Option<f64>,

    /// Time to exit after SIGTERM before SIGKILL [default: 5]
    #[arg(long, value_name = "SECS", value_parser = parse_secs, help_heading = TIME)]
    pub grace_secs: Option<f64>,

    /// Compiler processes of the job [default: 1 per 6G of RAM, heavy: 4G]
    ///
    /// Sets CARGO_BUILD_JOBS, CMAKE_BUILD_PARALLEL_LEVEL and GOMAXPROCS. The flag replaces a value you exported; the default only fills in a missing one and is
    /// at most the CPU count.
    #[arg(long, value_name = "N", value_parser = parse_count, conflicts_with = "no_env", help_heading = CARGO)]
    pub jobs: Option<usize>,

    /// Test threads of the job [default: 1 per 6G of RAM]
    ///
    /// Sets RUST_TEST_THREADS, NEXTEST_TEST_THREADS, VITEST_MAX_WORKERS and
    /// PYTEST_XDIST_AUTO_NUM_WORKERS. The flag replaces values you exported; the default only fills in missing ones.
    #[arg(long, value_name = "N", value_parser = parse_count, conflicts_with = "no_env", help_heading = CARGO)]
    pub test_threads: Option<usize>,

    /// Leave the tools' environment variables alone
    ///
    /// Sets none of the variables of --jobs and --test-threads, nor CARGO_INCREMENTAL.
    #[arg(long, help_heading = CARGO)]
    pub no_env: bool,

    /// This job uses the GPU: it also takes a GPU slot
    ///
    /// [env: MEMGATE_GPU]
    #[arg(long, help_heading = GPU)]
    pub gpu: bool,

    /// GPU jobs allowed at once on this machine [default: 1]
    #[arg(long, value_name = "N", value_parser = parse_count, help_heading = GPU)]
    pub gpu_slots: Option<usize>,

    /// Turn hang protection off for this job
    ///
    /// Hang protection kills a job that is about to freeze the machine. It watches for kernel
    /// GPU-leak reports, system stalls and runaway GPU memory. On by default on macOS.
    #[arg(long, help_heading = GPU)]
    pub no_hang_gate: bool,

    /// Kill the job if the system stalls this long; 0 = off [default: 3]
    ///
    /// A stall is a monitor tick that arrives this many seconds late.
    #[arg(long, value_name = "SECS", value_parser = parse_secs, help_heading = GPU)]
    pub stall_secs: Option<f64>,

    /// Kill the job if it leaks N GPU resources [default: 400000]
    ///
    /// As reported by the kernel for any process of the job.
    #[arg(long, value_name = "N", value_parser = parse_count, help_heading = GPU)]
    pub gpu_leak_count: Option<usize>,

    /// Kill a --gpu job that grows by SIZE too fast; 0 = off [default: 2]
    ///
    /// Too fast means within --gpu-growth-secs.
    #[arg(long, value_name = "SIZE", value_parser = parse_size, help_heading = GPU)]
    pub gpu_growth_gb: Option<u64>,

    /// The time window for --gpu-growth-gb [default: 10]
    #[arg(long, value_name = "SECS", value_parser = parse_secs, help_heading = GPU)]
    pub gpu_growth_secs: Option<f64>,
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
            class: match (self.heavy, self.light) {
                (true, _) => Some(Class::Heavy),
                (_, true) => Some(Class::Light),
                _ => None,
            },
            heavy_slots: self.heavy_slots,
        }
    }
}

#[derive(Debug, Clone, Default, Args)]
pub struct GuardArgs {
    #[command(flatten)]
    pub settings: SettingsArgs,

    /// Run alone: wait for running jobs, and hold back new ones
    #[arg(long, help_heading = QUEUE)]
    pub exclusive: bool,

    /// Print only errors and kill reasons
    #[arg(short, long)]
    pub quiet: bool,
}

#[derive(Debug, Args)]
pub struct RunArgs {
    #[command(flatten)]
    pub guard: GuardArgs,

    /// The command to run; memgate's own options go before it
    #[arg(value_name = "CMD", required = true, trailing_var_arg = true)]
    pub cmd: Vec<OsString>,
}

#[derive(Debug, Args)]
pub struct BatchArgs {
    #[command(flatten)]
    pub guard: GuardArgs,

    /// Run up to N commands at once [default: --slots]
    ///
    /// Each command still needs a free slot.
    #[arg(short = 'j', long = "parallel", value_name = "N", value_parser = parse_count)]
    pub parallel: Option<usize>,

    /// Run one command at a time, in order (same as -j 1)
    #[arg(long, conflicts_with = "parallel")]
    pub seq: bool,

    /// Keep starting commands after one fails
    #[arg(short = 'k', long)]
    pub keep_going: bool,

    /// File with one command per line; `-` or nothing reads stdin
    ///
    /// Each line runs through `sh -c`. Blank lines and `#` comments are skipped.
    #[arg(value_name = "FILE")]
    pub file: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct StatusArgs {
    /// Print JSON instead of text
    #[arg(long)]
    pub json: bool,

    /// Print once with full commands and folders, even if lines wrap
    #[arg(short, long, conflicts_with = "json")]
    pub wide: bool,

    /// Print once and exit instead of updating live
    ///
    /// Output that does not go to a terminal is always printed once.
    #[arg(long)]
    pub once: bool,

    /// Seconds between live updates
    #[arg(short, long, short_alias = 'n', value_name = "SECS", value_parser = parse_secs, default_value = "1")]
    pub interval: f64,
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
        "guide",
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
    fn short_help_fits_a_terminal() {
        let mut cli = Cli::command();
        cli.build();
        for name in ["run", "batch", "status", "config"] {
            let help = cli.find_subcommand_mut(name).unwrap().render_help();
            for line in help.to_string().lines() {
                assert!(line.chars().count() <= 100, "{name}: {line}");
            }
        }
        for line in cli.render_help().to_string().lines() {
            assert!(line.chars().count() <= 80, "{line}");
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
    fn class_flags() {
        let class = |args: &[&str]| run(args).guard.settings.overrides().class;
        assert_eq!(class(&["memgate", "x"]), None);
        assert_eq!(class(&["memgate", "--heavy", "x"]), Some(Class::Heavy));
        assert_eq!(class(&["memgate", "--light", "x"]), Some(Class::Light));
        assert!(parse(&["memgate", "run", "--light", "--heavy", "--", "x"]).is_err());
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
            Cmd::Status(s) => assert!(s.json && !s.wide),
            other => panic!("{other:?}"),
        }
        assert!(parse(&["memgate", "status", "-w"]).is_ok());
        assert!(matches!(
            parse(&["memgate", "guide"]).unwrap().command,
            Cmd::Guide
        ));
        for args in [&["-i", "0.5"], &["-n", "0.5"]] {
            match parse(&["memgate", "status", args[0], args[1]])
                .unwrap()
                .command
            {
                Cmd::Status(s) => assert_eq!((s.interval, s.once), (0.5, false)),
                other => panic!("{other:?}"),
            }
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
