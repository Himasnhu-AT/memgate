//! One guarded job: queue for admission, run the command in its own process
//! group, watch its memory, and stop the whole tree when needed.

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::config::Settings;
use crate::ledger::{self, AdmitParams, Class, Decision, Entry, State, Store};
use crate::sys::{self, Proc};
use crate::units::{fmt_dur, fmt_size};
use crate::{signals, terminal, tree};

/// How often the child and signals are checked between memory polls.
const TICK: Duration = Duration::from_millis(20);
/// How often a job that is still waiting says so.
const STILL_WAITING: Duration = Duration::from_secs(300);

pub struct JobSpec {
    pub argv: Vec<OsString>,
    /// The command as shown in messages and `memgate status`.
    pub label: String,
    pub settings: Settings,
    pub exclusive: bool,
    pub retry: u32,
    /// Extra environment for the command.
    pub env: Vec<(String, String)>,
    pub quiet: bool,
    /// Give the job the terminal (see `terminal`).
    pub interactive: bool,
    pub stdin_null: bool,
    /// Take part in machine-wide coordination. Off for a memgate running
    /// inside another memgate job, which already holds a slot.
    pub gated: bool,
    /// Prefix for messages: `memgate` or `memgate[3]` in a batch.
    pub prefix: String,
}

impl JobSpec {
    fn say(&self, msg: &str) {
        if !self.quiet {
            note!("{}: {msg}", self.prefix);
        }
    }

    fn warn(&self, msg: &str) {
        note!("{}: {msg}", self.prefix);
    }

    fn hint_not_found(&self) {
        self.say("memgate's own commands are run, batch, status, config and guide");
        self.say(
            "shell syntax (cd, &&, |, VAR=x) needs a shell: memgate -- sh -c 'cd app && make'",
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Killed {
    /// The job passed its own `--max-gb`.
    Cap,
    /// The machine fell under `--floor-gb` and this was the newest job.
    Pressure,
    /// The job ran longer than `--max-secs`.
    Timeout,
    /// The hang gate stopped it: a kernel GPU-leak report, a system stall, or runaway GPU memory.
    Hang,
}

#[derive(Debug, Clone)]
pub struct Outcome {
    pub code: i32,
    pub peak: u64,
    pub elapsed: Duration,
    pub killed: Option<Killed>,
    /// A signal (Ctrl-C, SIGTERM, SIGHUP) arrived while the job was queued or running.
    pub interrupted: bool,
    /// The job never started (interrupted while queued, or not runnable).
    pub started: bool,
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// The command line as one string, quoting arguments that need it.
pub fn label(argv: &[OsString]) -> String {
    let mut s = argv
        .iter()
        .map(|a| {
            let a = a.to_string_lossy();
            if a.is_empty()
                || a.chars()
                    .any(|c| c.is_whitespace() || "'\"\\$`;&|<>(){}*?".contains(c))
            {
                format!("'{}'", a.replace('\'', "'\\''"))
            } else {
                a.into_owned()
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    if s.chars().count() > 300 {
        s = s.chars().take(299).collect::<String>() + "…";
    }
    s
}

/// Whether `name` is a bare command name that no PATH folder has. Waiting in
/// the queue only to find that out would help nobody.
fn not_in_path(name: &OsStr) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    !name.as_bytes().contains(&b'/') && !std::env::split_paths(&path).any(|d| d.join(name).exists())
}

/// What to do after memgate killed the job, for whoever (or whatever) reads
/// its output.
fn advice(kind: Killed, spec: &JobSpec) -> Vec<String> {
    let s = &spec.settings;
    let mut command = label(&spec.argv);
    if command.ends_with('…') {
        command = "COMMAND".into();
    }
    let light = s.class == Class::Light;
    let mut out = vec![format!(
        "exit 137 means memgate stopped this {} job; the command itself did not fail",
        s.class
    )];
    match kind {
        Killed::Cap if light => {
            out.push(format!(
                "light jobs get {}. If it needs more, run it as a heavy job (up to {}, {} at a time):",
                fmt_size(s.max),
                fmt_size(s.heavy.max),
                s.heavy_slots
            ));
            out.push(format!("  memgate run --heavy -- {command}"));
            out.push(
                "or make it smaller: fewer workers (--jobs 2, --test-threads 2), or one package at a time"
                    .into(),
            );
        }
        Killed::Cap => {
            out.push(format!(
                "raise the cap if the machine has room (--max-gb N, now {}), or make the job smaller",
                fmt_size(s.max)
            ));
        }
        Killed::Pressure => {
            out.push(
                "all jobs and apps together used too much memory. Run it again as it is;".into(),
            );
            out.push("it waits until there is room. --retry 2 does that by itself.".into());
        }
        Killed::Timeout => {
            out.push("if it was still making progress, raise --max-secs (0 = no limit)".into());
        }
        Killed::Hang => {
            out.push(
                "it was about to freeze the machine. Don't just run it again: make it use".into(),
            );
            out.push("less GPU memory first, or ask the user".into());
        }
    }
    out.push("all rules and limits: memgate guide".into());
    out
}

/// Runs the job to completion, including re-queues after pressure kills.
pub fn run(store: &Store, spec: &JobSpec) -> Outcome {
    let t0 = Instant::now();
    let mut out = Outcome {
        code: 0,
        peak: 0,
        elapsed: Duration::ZERO,
        killed: None,
        interrupted: false,
        started: false,
    };
    if not_in_path(&spec.argv[0]) {
        spec.warn(&format!("cannot run `{}`: command not found", spec.label));
        spec.hint_not_found();
        out.code = 127;
        return out;
    }
    let gate = if spec.gated {
        match Gate::register(store, spec) {
            Ok(g) => Some(g),
            Err(e) => {
                spec.warn(&format!(
                    "cannot use the state directory {}: {e}",
                    store.dir().display()
                ));
                out.code = 1;
                return out;
            }
        }
    } else {
        None
    };
    let mut retries_left = spec.retry;
    loop {
        if let Some(g) = &gate {
            if let Err(sig) = g.wait_turn(spec) {
                out.code = 128 + sig;
                out.interrupted = true;
                break;
            }
        }
        let r = supervise(gate.as_ref(), spec);
        out.started |= r.started;
        out.peak = out.peak.max(r.peak);
        out.code = r.code;
        out.killed = r.killed;
        out.interrupted = r.interrupted;
        if let (Some(g), Some(Killed::Pressure), false) = (&gate, r.killed, r.interrupted) {
            if retries_left > 0 {
                retries_left -= 1;
                g.requeue();
                spec.say(&format!(
                    "re-queued after the memory-pressure kill (retry {} of {})",
                    spec.retry - retries_left,
                    spec.retry
                ));
                continue;
            }
        }
        break;
    }
    if let (Some(kind), false) = (out.killed, out.interrupted) {
        for line in advice(kind, spec) {
            spec.say(&line);
        }
    }
    out.elapsed = t0.elapsed();
    out
}

/// This job's place in the ledger. Dropping it removes the entry.
struct Gate<'a> {
    store: &'a Store,
    id: u64,
    template: Entry,
}

impl<'a> Gate<'a> {
    fn register(store: &'a Store, spec: &JobSpec) -> io::Result<Gate<'a>> {
        let mut template = Entry {
            id: 0,
            owner_pid: std::process::id() as i32,
            owner_start: sys::self_start(),
            state: State::Waiting,
            exclusive: spec.exclusive,
            command: spec.label.clone(),
            cwd: std::env::current_dir()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            queued_ms: now_ms(),
            started_ms: None,
            reserve: spec.settings.reserve,
            child_pid: None,
            child_start: None,
            rss: 0,
            peak: 0,
            kill_request: None,
            slots: spec.settings.slots,
            gpu: spec.settings.gpu,
            class: Some(spec.settings.class),
        };
        let (id, others) = store.with(|l| {
            let id = l.next_id.max(1);
            l.next_id = id + 1;
            template.id = id;
            l.entries.push(template.clone());
            (id, l.other_slots(template.slots, id))
        })?;
        template.id = id;
        if !others.is_empty() {
            let list: Vec<String> = others.iter().map(|n| n.to_string()).collect();
            spec.say(&format!(
                "this job uses slots = {}, but other jobs in the ledger use {}; \
                 set `slots` in the shared config file so every caller agrees",
                template.slots,
                list.join(", ")
            ));
        }
        Ok(Gate {
            store,
            id,
            template,
        })
    }

    /// Our entry, put back if it went missing (the ledger was reset).
    fn entry<'l>(&self, l: &'l mut ledger::Ledger) -> &'l mut Entry {
        if l.get(self.id).is_none() {
            l.entries.push(self.template.clone());
            l.next_id = l.next_id.max(self.id + 1);
        }
        l.get_mut(self.id).expect("entry just ensured")
    }

    /// Waits until admitted. `Err(signal)` if interrupted first.
    fn wait_turn(&self, spec: &JobSpec) -> Result<(), i32> {
        let s = &spec.settings;
        let params = AdmitParams {
            slots: s.slots,
            heavy_slots: s.heavy_slots,
            need: s.start.max(s.floor),
            ramp_ms: s.ramp.as_millis() as u64,
            gpu_slots: s.gpu_slots,
        };
        let since = Instant::now();
        let mut shown: Option<std::mem::Discriminant<ledger::WaitReason>> = None;
        let mut next_note = since + STILL_WAITING;
        loop {
            if let Some(sig) = signals::received() {
                return Err(sig);
            }
            let available = sys::available_memory();
            let now = now_ms();
            let decision = self.store.with(|l| {
                // An older memgate may have rewritten the entry without these.
                let e = self.entry(l);
                e.gpu = self.template.gpu;
                e.class = self.template.class;
                let d = ledger::admit(l, self.id, available, &params, now);
                if d == Decision::Admit {
                    let e = self.entry(l);
                    e.state = State::Running;
                    e.started_ms = Some(now);
                    e.kill_request = None;
                }
                d
            });
            match decision {
                Ok(Decision::Admit) => {
                    if shown.is_some() {
                        spec.say(&format!(
                            "starting after {} in the queue",
                            fmt_dur(since.elapsed())
                        ));
                    }
                    return Ok(());
                }
                Ok(Decision::Wait(reason)) => {
                    let kind = std::mem::discriminant(&reason);
                    if shown != Some(kind) {
                        spec.say(&format!("waiting: {reason}"));
                        if shown.is_none() {
                            self.explain_wait(spec);
                        }
                        shown = Some(kind);
                    } else if Instant::now() >= next_note {
                        let waited = fmt_dur(since.elapsed());
                        spec.say(&format!("still waiting after {waited}: {reason}"));
                        next_note = Instant::now() + STILL_WAITING;
                    }
                }
                Err(e) => spec.warn(&format!("ledger error: {e}; retrying")),
            }
            nap(s.poll);
        }
    }

    /// Said once, for a reader who has not met memgate before.
    fn explain_wait(&self, spec: &JobSpec) {
        let s = &spec.settings;
        if s.class == Class::Heavy {
            spec.say(&format!(
                "this is a heavy job because {}; at most {} run at a time",
                s.class_why,
                s.heavy_slots.max(s.gpu_slots)
            ));
        }
        spec.say("this is normal and it will start by itself: don't cancel it, rerun it or go around memgate");
        spec.say("see the queue: memgate status --once; rules and limits: memgate guide");
    }

    fn set_child(&self, pid: i32, start: u64) {
        let _ = self.store.with(|l| {
            let e = self.entry(l);
            e.child_pid = Some(pid);
            e.child_start = Some(start);
        });
    }

    /// Reports RSS and decides on machine pressure. Returns a reason if this
    /// job must be killed for pressure (chosen by us or by another memgate).
    fn tick(&self, rss: u64, peak: u64, available: u64, s: &Settings) -> Option<String> {
        let now = now_ms();
        let settle = s.settle.as_millis() as u64;
        let ramp = s.ramp.as_millis() as u64;
        self.store
            .with(|l| {
                let e = self.entry(l);
                e.rss = rss;
                e.peak = peak;
                e.gpu = self.template.gpu;
                e.class = self.template.class;
                let mut mine = e.kill_request.take();
                if mine.is_none() && available < s.floor {
                    if let Some(victim) = ledger::pressure_victim(l, now, settle, ramp) {
                        let why = format!(
                            "available memory {} is under the floor of {}; stopping the newest light job first",
                            fmt_size(available),
                            fmt_size(s.floor)
                        );
                        if victim == self.id {
                            mine = Some(why);
                        } else if let Some(v) = l.get_mut(victim) {
                            v.kill_request = Some(why);
                        }
                    }
                }
                if mine.is_some() {
                    self.entry(l).state = State::Killing;
                    l.last_pressure_kill_ms = now;
                }
                mine
            })
            .ok()
            .flatten()
    }

    fn mark_killing(&self) {
        let _ = self.store.with(|l| self.entry(l).state = State::Killing);
    }

    fn pressure_kill_done(&self) {
        let _ = self.store.with(|l| l.last_pressure_kill_ms = now_ms());
    }

    fn requeue(&self) {
        let _ = self.store.with(|l| {
            let e = self.entry(l);
            // Same ticket: a retried job keeps its place ahead of later arrivals.
            e.state = State::Waiting;
            e.started_ms = None;
            e.child_pid = None;
            e.child_start = None;
            e.rss = 0;
            e.kill_request = None;
        });
    }
}

impl Drop for Gate<'_> {
    fn drop(&mut self) {
        let id = self.id;
        let _ = self.store.with(|l| l.entries.retain(|e| e.id != id));
    }
}

/// Sleeps up to `d`, returning early when a signal arrives.
fn nap(d: Duration) {
    let end = Instant::now() + d;
    let seen = signals::count();
    while signals::count() == seen {
        let now = Instant::now();
        if now >= end {
            return;
        }
        sleep(TICK.min(end - now));
    }
}

enum ChildState {
    Running,
    Stopped,
    Exited(i32),
}

fn poll_child(pid: i32) -> ChildState {
    let mut status = 0;
    // SAFETY: waitpid on our own child.
    let r = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG | libc::WUNTRACED) };
    if r == 0 {
        ChildState::Running
    } else if r == pid {
        if libc::WIFSTOPPED(status) {
            ChildState::Stopped
        } else {
            ChildState::Exited(status)
        }
    } else if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
        ChildState::Running
    } else {
        // ECHILD: nothing left to wait for.
        ChildState::Exited(255 << 8)
    }
}

fn exit_code(status: i32) -> i32 {
    if libc::WIFEXITED(status) {
        libc::WEXITSTATUS(status)
    } else if libc::WIFSIGNALED(status) {
        128 + libc::WTERMSIG(status)
    } else {
        1
    }
}

struct RunResult {
    code: i32,
    peak: u64,
    killed: Option<Killed>,
    interrupted: bool,
    started: bool,
}

/// Spawns the command and watches it until it exits.
fn supervise(gate: Option<&Gate>, spec: &JobSpec) -> RunResult {
    let s = &spec.settings;
    let mut res = RunResult {
        code: 0,
        peak: 0,
        killed: None,
        interrupted: false,
        started: false,
    };
    let mut cmd = Command::new(&spec.argv[0]);
    cmd.args(&spec.argv[1..]);
    cmd.envs(spec.env.iter().map(|(k, v)| (k, v)));
    if let Some(g) = gate {
        // Lets a memgate inside this job know it already holds a slot.
        cmd.env("MEMGATE_JOB_ID", g.id.to_string());
    }
    if spec.stdin_null {
        cmd.stdin(Stdio::null());
    }
    let interactive = spec.interactive;
    // SAFETY: child_setup only makes async-signal-safe calls.
    unsafe {
        cmd.pre_exec(move || terminal::child_setup(interactive));
    }
    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            spec.warn(&format!("cannot run `{}`: {e}", spec.label));
            if e.kind() == io::ErrorKind::NotFound {
                spec.hint_not_found();
            }
            res.code = if e.kind() == io::ErrorKind::NotFound {
                127
            } else {
                126
            };
            return res;
        }
    };
    res.started = true;
    let pid = child.id() as i32;
    // We reap the child ourselves with waitpid; std's handle is not needed.
    drop(child);
    if let Some(g) = gate {
        g.set_child(pid, sys::proc_start(pid).unwrap_or(0));
    }

    // Hang gate: watches for a GPU leak, a system stall and GPU memory growth.
    let watch = if spec.gated {
        crate::hang::subscribe(s)
    } else {
        None
    };
    if let Some(w) = &watch {
        w.set_leader(pid);
    }

    let mut members: Vec<Proc> = Vec::new();
    let mut deadline: Option<Instant> = None;
    let mut hard_killed = false;
    // Start at 0 so a signal that arrived while we were spawning is forwarded too.
    let mut seen_signals = 0;
    let started = Instant::now();
    let mut next_check = started;

    let status = loop {
        match poll_child(pid) {
            ChildState::Exited(st) => break st,
            ChildState::Stopped if interactive => terminal::suspend_with(pid),
            ChildState::Stopped | ChildState::Running => {}
        }
        let now = Instant::now();

        let n = signals::count();
        if n > seen_signals {
            seen_signals = n;
            res.interrupted = true;
            let sig = signals::last();
            if deadline.is_none() {
                if let Some(g) = gate {
                    g.mark_killing();
                }
                tree::signal(pid, &tree::current_with(pid, &members), sig);
                deadline = Some(now + s.grace);
            } else if !hard_killed {
                // A second signal: stop waiting.
                tree::signal(pid, &tree::current_with(pid, &members), libc::SIGKILL);
                hard_killed = true;
            }
        }
        if let Some(d) = deadline {
            if !hard_killed && now >= d {
                tree::signal(pid, &tree::current_with(pid, &members), libc::SIGKILL);
                hard_killed = true;
            }
        }

        if deadline.is_none() {
            if let Some(limit) = s.max_secs.filter(|l| now.duration_since(started) >= *l) {
                if let Some(g) = gate {
                    g.mark_killing();
                }
                spec.warn(&format!(
                    "killing `{}`: it ran for {}, over the time limit of {}",
                    spec.label,
                    fmt_dur(now.duration_since(started)),
                    fmt_dur(limit)
                ));
                res.killed = Some(Killed::Timeout);
                tree::signal(pid, &tree::current_with(pid, &members), libc::SIGTERM);
                deadline = Some(now + s.grace);
            }
        }

        if deadline.is_none() {
            if let Some(why) = watch.as_ref().and_then(|w| w.take()) {
                if let Some(g) = gate {
                    g.mark_killing();
                }
                spec.warn(&format!("killed `{}`: {why}", spec.label));
                res.killed = Some(Killed::Hang);
                // The leaker may have started since the last poll.
                let fresh = tree::members(&sys::processes(), pid);
                if !fresh.is_empty() {
                    members = fresh;
                }
                tree::signal(pid, &members, libc::SIGTERM);
                deadline = Some(now + s.grace.min(crate::hang::HANG_GRACE));
            }
        }

        if now >= next_check {
            next_check = now + s.poll;
            let current = tree::members(&sys::processes(), pid);
            let rss = tree::total_rss(&current);
            if !current.is_empty() {
                members = current;
            }
            res.peak = res.peak.max(rss);
            if let Some(w) = &watch {
                w.observe_footprint(now, rss);
            }
            if deadline.is_none() {
                let mut reason = None;
                if rss > s.max {
                    reason = Some((
                        Killed::Cap,
                        format!(
                            "its memory {} is over the cap of {}",
                            fmt_size(rss),
                            fmt_size(s.max)
                        ),
                    ));
                    if let Some(g) = gate {
                        g.mark_killing();
                    }
                } else if let Some(g) = gate {
                    let available = sys::available_memory();
                    if let Some(why) = g.tick(rss, res.peak, available, s) {
                        reason = Some((Killed::Pressure, why));
                    }
                }
                if let Some((kind, why)) = reason {
                    spec.warn(&format!("killing `{}`: {why}", spec.label));
                    res.killed = Some(kind);
                    tree::signal(pid, &members, libc::SIGTERM);
                    deadline = Some(now + s.grace);
                }
            }
        }
        sleep(TICK);
    };

    // After a kill or a signal, nothing of the job may outlive it.
    if res.killed.is_some() || res.interrupted || libc::WIFSIGNALED(status) {
        let left = tree::current_with(pid, &members);
        tree::signal(pid, &left, libc::SIGKILL);
    }
    if interactive {
        terminal::take_back();
    }
    res.code = if res.killed.is_some() {
        137
    } else {
        exit_code(status)
    };
    if res.killed == Some(Killed::Pressure) {
        if let Some(g) = gate {
            g.pressure_kill_done();
        }
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_quote_what_a_shell_would_split() {
        let argv: Vec<OsString> = ["cargo", "build", "--release", "a b", "it's", ""]
            .iter()
            .map(OsString::from)
            .collect();
        assert_eq!(label(&argv), r#"cargo build --release 'a b' 'it'\''s' ''"#);
        let long: Vec<OsString> = vec![OsString::from("x".repeat(500))];
        assert_eq!(label(&long).chars().count(), 300);
    }

    #[test]
    fn missing_commands_are_found_out_early() {
        assert!(!not_in_path(OsStr::new("sh")));
        assert!(not_in_path(OsStr::new("definitely-not-a-command-xyz")));
        // A path may name something an earlier job in the queue builds.
        assert!(!not_in_path(OsStr::new("target/not-built-yet")));
    }

    #[test]
    fn exit_codes() {
        assert_eq!(exit_code(3 << 8), 3);
        assert_eq!(exit_code(libc::SIGKILL), 137);
        assert_eq!(exit_code(libc::SIGINT), 130);
    }
}
