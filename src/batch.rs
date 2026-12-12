//! `memgate batch`: a list of commands, each a guarded job.

use std::ffi::OsString;
use std::io::Read;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Instant;

use crate::cli::BatchArgs;
use crate::job::{self, JobSpec, Killed, Outcome};
use crate::units::{fmt_dur, fmt_size};
use crate::{config, signals};

/// Commands from a batch file: one per line; blank lines and `#` comments skipped.
pub fn parse_commands(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(String::from)
        .collect()
}

fn read_input(a: &BatchArgs) -> Result<String, String> {
    match &a.file {
        Some(p) if p.as_os_str() != "-" => {
            std::fs::read_to_string(p).map_err(|e| format!("cannot read {}: {e}", p.display()))
        }
        _ => {
            let mut s = String::new();
            std::io::stdin()
                .read_to_string(&mut s)
                .map_err(|e| format!("cannot read stdin: {e}"))?;
            Ok(s)
        }
    }
}

pub fn main(a: BatchArgs) -> i32 {
    let quiet = a.guard.quiet;
    let g = &a.guard.settings;
    let settings = match config::load(&g.overrides(), g.profile.as_deref()) {
        Ok(r) => r.settings,
        Err(e) => {
            note!("memgate: {e}");
            return 2;
        }
    };
    let commands = match read_input(&a) {
        Ok(t) => parse_commands(&t),
        Err(e) => {
            note!("memgate: {e}");
            return 2;
        }
    };
    if commands.is_empty() {
        if !quiet {
            note!("memgate: batch: no commands");
        }
        return 0;
    }
    let store = match crate::open_store() {
        Ok(s) => s,
        Err(e) => {
            note!("memgate: {e}");
            return 1;
        }
    };
    signals::install();
    let gated = !crate::is_nested(&store);
    let env = crate::job_env(&settings);
    let workers = if a.seq {
        1
    } else {
        a.parallel.unwrap_or(settings.slots)
    }
    .clamp(1, commands.len());

    let t0 = Instant::now();
    let next = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    let results: Mutex<Vec<Option<Outcome>>> = Mutex::new(vec![None; commands.len()]);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                if stop.load(Ordering::SeqCst) || signals::received().is_some() {
                    break;
                }
                let i = next.fetch_add(1, Ordering::SeqCst);
                let Some(line) = commands.get(i) else { break };
                let spec = JobSpec {
                    argv: vec![
                        OsString::from("sh"),
                        OsString::from("-c"),
                        OsString::from(line),
                    ],
                    label: line.clone(),
                    settings: settings.clone(),
                    exclusive: a.guard.exclusive,
                    retry: settings.retry,
                    env: env.clone(),
                    quiet,
                    interactive: false,
                    stdin_null: true,
                    gated,
                    prefix: format!("memgate[{}]", i + 1),
                };
                let out = job::run(&store, &spec);
                let failed = out.code != 0;
                results.lock().unwrap_or_else(|e| e.into_inner())[i] = Some(out);
                if failed && !a.keep_going {
                    stop.store(true, Ordering::SeqCst);
                }
            });
        }
    });

    let results = results.into_inner().unwrap_or_else(|e| e.into_inner());
    let ok = results.iter().flatten().filter(|o| o.code == 0).count();
    let not_run = results
        .iter()
        .filter(|o| o.as_ref().is_none_or(|o| !o.started))
        .count();
    let failed = commands.len() - ok - not_run;
    if !quiet {
        note!(
            "memgate: batch: {ok} ok, {failed} failed, {not_run} not run ({})",
            fmt_dur(t0.elapsed())
        );
        for (cmd, r) in commands.iter().zip(&results) {
            let line = match r {
                Some(o) if o.started => format!(
                    "{:<12} {:>7}  {:>8}",
                    status_word(o),
                    fmt_dur(o.elapsed),
                    fmt_size(o.peak)
                ),
                _ => format!("{:<12} {:>7}  {:>8}", "not run", "", ""),
            };
            note!("  {line}  {cmd}");
        }
    }
    if let Some(sig) = signals::received() {
        128 + sig
    } else if failed + not_run > 0 {
        1
    } else {
        0
    }
}

fn status_word(o: &Outcome) -> String {
    match o.killed {
        Some(Killed::Cap) => "killed (cap)".into(),
        Some(Killed::Pressure) => "killed (low)".into(),
        Some(Killed::Timeout) => "killed (time)".into(),
        Some(Killed::Hang) => "killed (hang)".into(),
        None if o.interrupted => "interrupted".into(),
        None if o.code == 0 => "ok".into(),
        None => format!("exit {}", o.code),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_skip_blanks_and_comments() {
        let text = "# build everything\ncargo build\n\n   cargo test --workspace  \n#cargo bench\n";
        assert_eq!(
            parse_commands(text),
            vec!["cargo build", "cargo test --workspace"]
        );
        assert!(parse_commands("\n# nothing\n").is_empty());
    }
}
