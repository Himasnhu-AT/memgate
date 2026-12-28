//! memgate: run commands without letting them exhaust the machine's memory,
//! coordinated machine-wide across every terminal and agent that uses it.

/// Like `eprintln!`, but never panics: a closed stderr must not take
/// memgate down while it is supervising a job.
macro_rules! note {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), $($arg)*);
    }};
}

mod batch;
mod cli;
mod config;
mod config_cmd;
mod guide;
mod hang;
mod job;
mod ledger;
mod live;
mod signals;
mod status;
mod sys;
mod terminal;
mod tree;
mod ui;
mod units;

use clap::{CommandFactory, Parser};

use crate::cli::{Cli, Cmd, RunArgs};
use crate::config::Settings;
use crate::job::{JobSpec, Killed};
use crate::ledger::{State, Store};
use crate::units::{fmt_dur, fmt_size};

fn main() {
    let args = cli::normalize(std::env::args_os().collect());
    let cli = match Cli::try_parse_from(args) {
        Ok(c) => c,
        Err(e) => {
            let _ = e.print();
            std::process::exit(if e.use_stderr() { 2 } else { 0 });
        }
    };
    let code = match cli.command {
        Cmd::Run(a) => run(a),
        Cmd::Batch(a) => batch::main(a),
        Cmd::Status(a) => status::main(a),
        Cmd::Config(a) => config_cmd::main(a.command),
        Cmd::Guide => guide::main(),
        Cmd::Completions(a) => {
            clap_complete::generate(
                a.shell,
                &mut Cli::command(),
                "memgate",
                &mut std::io::stdout(),
            );
            0
        }
    };
    std::process::exit(code);
}

pub(crate) fn open_store() -> Result<Store, String> {
    let dir = ledger::state_dir()?;
    Store::open(dir.clone()).map_err(|e| format!("cannot create {}: {e}", dir.display()))
}

/// True inside another memgate job (`MEMGATE_JOB_ID` names a running entry):
/// that job already holds a slot, so taking another could deadlock.
pub(crate) fn is_nested(store: &Store) -> bool {
    let Some(id) = std::env::var("MEMGATE_JOB_ID")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    else {
        return false;
    };
    store
        .read()
        .map(|l| l.get(id).is_some_and(|e| e.state != State::Waiting))
        .unwrap_or(false)
}

pub(crate) fn job_env(s: &Settings) -> Vec<(String, String)> {
    config::tool_env(&|k| std::env::var_os(k).is_some(), s)
}

fn run(a: RunArgs) -> i32 {
    let quiet = a.guard.quiet;
    let g = &a.guard.settings;
    let settings = match config::load(&g.overrides(), g.profile.as_deref()) {
        Ok(r) => r.settings,
        Err(e) => {
            note!("memgate: {e}");
            note!("memgate: the command was not run. Settings and where they come from:");
            note!("memgate:   memgate config show, memgate config check, memgate guide");
            return 2;
        }
    };
    let store = match open_store() {
        Ok(s) => s,
        Err(e) => {
            note!("memgate: {e}");
            return 1;
        }
    };
    signals::install();
    let retry = settings.retry;
    let spec = JobSpec {
        label: job::label(&a.cmd),
        env: job_env(&settings),
        argv: a.cmd,
        settings,
        exclusive: a.guard.exclusive,
        retry,
        quiet,
        interactive: terminal::is_interactive(),
        stdin_null: false,
        gated: !is_nested(&store),
        prefix: "memgate".to_string(),
    };
    let out = job::run(&store, &spec);
    if !quiet && out.started {
        let how = match out.killed {
            Some(Killed::Cap) => "killed at its cap, ",
            Some(Killed::Pressure) => "killed for low memory, ",
            Some(Killed::Timeout) => "killed at its time limit, ",
            Some(Killed::Hang) => "killed by the hang gate, ",
            None => "",
        };
        note!(
            "memgate: peak {}, {how}exit {}, {}",
            fmt_size(out.peak),
            out.code,
            fmt_dur(out.elapsed)
        );
    }
    out.code
}
