//! The machine-wide ledger of running and waiting jobs.
//!
//! There is no daemon. Every memgate process reads and rewrites one JSON file
//! (`ledger.json`) while holding an exclusive `flock` on `ledger.lock` in the
//! state directory. Each change is short: register, check admission, report
//! RSS, leave. Entries whose memgate died are removed by whoever next opens
//! the ledger, and any processes such a job left behind are killed.

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::sys;
use crate::tree;
use crate::units::fmt_size;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    /// In the queue.
    Waiting,
    /// Admitted; its command is running.
    Running,
    /// Being stopped by memgate; still counts as running until it is gone.
    Killing,
}

/// How much of the machine a job may use. Each class has its own queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Class {
    /// Builds, tests, linters: a small memory cap, several at once.
    Light,
    /// Training runs, huge links: a large cap, `heavy_slots` at once.
    Heavy,
}

impl fmt::Display for Class {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self {
            Class::Light => "light",
            Class::Heavy => "heavy",
        })
    }
}

/// An entry without a class (see `Entry::class_at`) is taken for heavy above this.
const UNMARKED_LIGHT: u64 = 4 << 30;

/// Once a heavy job has waited this long and only light jobs are in its way,
/// no more of them start until it has.
pub const HEAVY_PATIENCE_MS: u64 = 10 * 60 * 1000;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    /// Ticket number; lower numbers were queued first.
    pub id: u64,
    /// The memgate process that owns this entry, and its start time.
    pub owner_pid: i32,
    pub owner_start: u64,
    pub state: State,
    #[serde(default)]
    pub exclusive: bool,
    pub command: String,
    #[serde(default)]
    pub cwd: String,
    pub queued_ms: u64,
    #[serde(default)]
    pub started_ms: Option<u64>,
    /// Bytes this job claims while it ramps up.
    #[serde(default)]
    pub reserve: u64,
    #[serde(default)]
    pub child_pid: Option<i32>,
    #[serde(default)]
    pub child_start: Option<u64>,
    #[serde(default)]
    pub rss: u64,
    #[serde(default)]
    pub peak: u64,
    /// Set by another memgate that chose this job as the machine-pressure victim.
    #[serde(default)]
    pub kill_request: Option<String>,
    /// The `slots` setting this job's caller used (0 if unknown).
    #[serde(default)]
    pub slots: usize,
    /// A GPU job: counts against the machine-wide GPU lane. Older memgate
    /// versions do not know this field and drop it when they rewrite the
    /// ledger, so the owner writes it again on every poll.
    #[serde(default)]
    pub gpu: bool,
    /// Missing in entries of older versions, and dropped by them like `gpu`.
    #[serde(default)]
    pub class: Option<Class>,
}

impl Entry {
    /// The job's class. For an entry without one, a guess: from its memory
    /// once it has run for a while, before that from what it reserved.
    pub fn class_at(&self, now_ms: u64, ramp_ms: u64) -> Class {
        if let Some(c) = self.class {
            return c;
        }
        let settled = self
            .started_ms
            .is_some_and(|s| now_ms.saturating_sub(s) >= ramp_ms);
        let size = if settled {
            self.peak.max(self.rss)
        } else {
            self.reserve.max(self.peak)
        };
        if self.gpu || size > UNMARKED_LIGHT {
            Class::Heavy
        } else {
            Class::Light
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Ledger {
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub next_id: u64,
    /// When the last machine-pressure kill was made or finished.
    #[serde(default)]
    pub last_pressure_kill_ms: u64,
    #[serde(default)]
    pub entries: Vec<Entry>,
}

impl Ledger {
    /// `slots` values used by other jobs that differ from `mine`, ascending.
    /// Jobs of older versions, which have no class, are left out: they
    /// disagree until they are done and nobody can change that.
    pub fn other_slots(&self, mine: usize, except: u64) -> Vec<usize> {
        let mut v: Vec<usize> = self
            .entries
            .iter()
            .filter(|e| e.class.is_some())
            .filter(|e| e.id != except && e.slots != 0 && e.slots != mine)
            .map(|e| e.slots)
            .collect();
        v.sort_unstable();
        v.dedup();
        v
    }

    pub fn get(&self, id: u64) -> Option<&Entry> {
        self.entries.iter().find(|e| e.id == id)
    }

    pub fn get_mut(&mut self, id: u64) -> Option<&mut Entry> {
        self.entries.iter_mut().find(|e| e.id == id)
    }

    /// Running (and being-killed) entries, oldest admission first.
    pub fn running(&self) -> Vec<&Entry> {
        let mut v: Vec<&Entry> = self
            .entries
            .iter()
            .filter(|e| e.state != State::Waiting)
            .collect();
        v.sort_by_key(|e| (e.started_ms.unwrap_or(0), e.id));
        v
    }

    /// Waiting entries in ticket order.
    pub fn queue(&self) -> Vec<&Entry> {
        let mut v: Vec<&Entry> = self
            .entries
            .iter()
            .filter(|e| e.state == State::Waiting)
            .collect();
        v.sort_by_key(|e| e.id);
        v
    }

    /// Removes entries whose owner is gone (dead, or its pid now belongs to a
    /// different process) and returns them.
    pub fn remove_stale(&mut self, alive: &dyn Fn(i32, u64) -> bool) -> Vec<Entry> {
        let (keep, gone) = std::mem::take(&mut self.entries)
            .into_iter()
            .partition(|e| alive(e.owner_pid, e.owner_start));
        self.entries = keep;
        gone
    }
}

pub struct AdmitParams {
    /// Jobs of both classes together.
    pub slots: usize,
    /// Heavy jobs allowed at once, within `slots`. GPU jobs are heavy, so
    /// a larger `gpu_slots` raises it.
    pub heavy_slots: usize,
    /// Memory that must be free (after reservations) to start.
    pub need: u64,
    pub ramp_ms: u64,
    /// GPU jobs allowed at once, machine-wide.
    pub gpu_slots: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Decision {
    Admit,
    Wait(WaitReason),
}

#[derive(Debug, Clone, PartialEq)]
pub enum WaitReason {
    Queue {
        ahead: usize,
    },
    ExclusiveRunning,
    NeedsExclusive {
        running: usize,
    },
    Slots {
        running: usize,
        slots: usize,
    },
    GpuSlots {
        running: usize,
        slots: usize,
    },
    HeavySlots {
        running: usize,
        slots: usize,
    },
    /// A light job making room for a waiting heavy one.
    HeavyNext,
    Memory {
        available: u64,
        need: u64,
    },
}

impl fmt::Display for WaitReason {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            WaitReason::Queue { ahead } => write!(f, "{ahead} job(s) ahead in the queue"),
            WaitReason::ExclusiveRunning => write!(f, "an exclusive job is running"),
            WaitReason::NeedsExclusive { running } => {
                write!(f, "exclusive job; {running} other job(s) still running")
            }
            WaitReason::Slots { running, slots } => write!(f, "{running} of {slots} slots busy"),
            WaitReason::GpuSlots { running, slots } => {
                write!(f, "{running} of {slots} GPU slots busy")
            }
            WaitReason::HeavySlots { running, slots } => {
                write!(f, "{running} of {slots} heavy slots busy")
            }
            WaitReason::HeavyNext => write!(f, "a heavy job is next and needs the room"),
            WaitReason::Memory { available, need } => write!(
                f,
                "{} available after reservations, need {}",
                fmt_size(*available),
                fmt_size(*need)
            ),
        }
    }
}

/// Memory a running job has claimed but not yet used: its reservation minus
/// its RSS, during its first `ramp_ms`.
pub fn outstanding(e: &Entry, now_ms: u64, ramp_ms: u64) -> u64 {
    match e.started_ms {
        Some(s) if now_ms.saturating_sub(s) < ramp_ms => e.reserve.saturating_sub(e.rss),
        _ => 0,
    }
}

/// Whether waiting entry `id` may start now. Each class is a fair FIFO queue
/// of its own, so light jobs may pass a heavy one that waits for its slot or
/// for memory. Nothing passes an exclusive job, and where every slot may be
/// heavy there is a single queue.
pub fn admit(l: &Ledger, id: u64, available: u64, p: &AdmitParams, now_ms: u64) -> Decision {
    let Some(me) = l.get(id) else {
        return Decision::Wait(WaitReason::Queue { ahead: 0 });
    };
    let class = |e: &Entry| e.class_at(now_ms, p.ramp_ms);
    let heavy_slots = p.heavy_slots.max(p.gpu_slots);
    let two_queues = p.slots > heavy_slots;
    let queue = l.queue();
    let ahead = queue
        .iter()
        .filter(|e| e.id < id)
        .filter(|e| !two_queues || me.exclusive || e.exclusive || class(e) == class(me))
        .count();
    if ahead > 0 {
        return Decision::Wait(WaitReason::Queue { ahead });
    }
    let running = l.running();
    if running.iter().any(|e| e.exclusive) {
        return Decision::Wait(WaitReason::ExclusiveRunning);
    }
    if me.exclusive && !running.is_empty() {
        return Decision::Wait(WaitReason::NeedsExclusive {
            running: running.len(),
        });
    }
    if me.gpu {
        let busy = running.iter().filter(|e| e.gpu).count();
        if busy >= p.gpu_slots {
            return Decision::Wait(WaitReason::GpuSlots {
                running: busy,
                slots: p.gpu_slots,
            });
        }
    }
    let heavy = running.iter().filter(|e| class(e) == Class::Heavy).count();
    if two_queues && class(me) == Class::Heavy && heavy >= heavy_slots {
        return Decision::Wait(WaitReason::HeavySlots {
            running: heavy,
            slots: heavy_slots,
        });
    }
    if running.len() >= p.slots {
        return Decision::Wait(WaitReason::Slots {
            running: running.len(),
            slots: p.slots,
        });
    }
    if two_queues && class(me) == Class::Light && heavy < heavy_slots {
        if let Some(next) = queue.iter().find(|e| class(e) == Class::Heavy) {
            // Leave it the last free slot. If it still waits after a long
            // time, it needs the memory light jobs use: start no more of
            // them. With nothing running, holding back would not help it.
            let last_slot = running.len() + 1 >= p.slots;
            let waited = now_ms.saturating_sub(next.queued_ms);
            if last_slot || (waited >= HEAVY_PATIENCE_MS && !running.is_empty()) {
                return Decision::Wait(WaitReason::HeavyNext);
            }
        }
    }
    let held: u64 = running
        .iter()
        .map(|e| outstanding(e, now_ms, p.ramp_ms))
        .sum();
    let effective = available.saturating_sub(held);
    let need = p.need.max(me.reserve);
    if effective < need {
        return Decision::Wait(WaitReason::Memory {
            available: effective,
            need,
        });
    }
    Decision::Admit
}

/// The job to kill when the machine runs low: the most recently admitted
/// light job, or heavy job if there is no light one. A build is redone in
/// minutes, a training run may have hours to lose. `None` while a pressure kill is
/// already under way or finished less than `settle_ms` ago, so memory freed
/// by one kill is seen before choosing another.
pub fn pressure_victim(l: &Ledger, now_ms: u64, settle_ms: u64, ramp_ms: u64) -> Option<u64> {
    if l.entries
        .iter()
        .any(|e| e.state == State::Killing || e.kill_request.is_some())
    {
        return None;
    }
    if now_ms.saturating_sub(l.last_pressure_kill_ms) < settle_ms {
        return None;
    }
    l.entries
        .iter()
        .filter(|e| e.state == State::Running)
        .max_by_key(|e| {
            let light = e.class_at(now_ms, ramp_ms) == Class::Light;
            (light, e.started_ms.unwrap_or(0), e.id)
        })
        .map(|e| e.id)
}

/// The state directory: `$MEMGATE_STATE_DIR`, else `~/Library/Caches/memgate`
/// on macOS, `$XDG_RUNTIME_DIR/memgate` or `~/.cache/memgate` on Linux.
pub fn state_dir() -> Result<PathBuf, String> {
    let var = |k: &str| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    if let Some(d) = var("MEMGATE_STATE_DIR") {
        return Ok(d);
    }
    let home = var("HOME");
    if cfg!(target_os = "macos") {
        if let Some(h) = home {
            return Ok(h.join("Library/Caches/memgate"));
        }
    } else {
        if let Some(d) = var("XDG_RUNTIME_DIR") {
            return Ok(d.join("memgate"));
        }
        if let Some(d) = var("XDG_CACHE_HOME") {
            return Ok(d.join("memgate"));
        }
        if let Some(h) = home {
            return Ok(h.join(".cache/memgate"));
        }
    }
    Err("cannot find a state directory; set MEMGATE_STATE_DIR".to_string())
}

pub struct Store {
    dir: PathBuf,
}

impl Store {
    /// Opens (creating if needed) the state directory. A directory memgate
    /// creates is private to the user; an existing one is left as it is, so
    /// a shared directory can be set up deliberately.
    pub fn open(dir: PathBuf) -> io::Result<Store> {
        if !dir.exists() {
            fs::create_dir_all(&dir)?;
            let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
        }
        Ok(Store { dir })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn ledger_path(&self) -> PathBuf {
        self.dir.join("ledger.json")
    }

    /// Runs `f` on the ledger under the lock, after removing stale entries,
    /// and saves the ledger if anything changed.
    pub fn with<R>(&self, f: impl FnOnce(&mut Ledger) -> R) -> io::Result<R> {
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.dir.join("ledger.lock"))?;
        loop {
            // SAFETY: flock on an fd we own; released when `lock` is closed.
            if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } == 0 {
                break;
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
        let mut ledger = self.load();
        let stale = ledger.remove_stale(&sys::is_alive);
        for e in &stale {
            reap_orphans(e);
        }
        let before = ledger.clone();
        let out = f(&mut ledger);
        if ledger != before || !stale.is_empty() {
            self.save(&mut ledger)?;
        }
        drop(lock);
        Ok(out)
    }

    /// A copy of the ledger (after stale cleanup).
    pub fn read(&self) -> io::Result<Ledger> {
        self.with(|l| l.clone())
    }

    fn load(&self) -> Ledger {
        let path = self.ledger_path();
        match fs::read(&path) {
            Ok(bytes) if !bytes.is_empty() => serde_json::from_slice(&bytes).unwrap_or_else(|e| {
                let bad = self.dir.join("ledger.json.corrupt");
                let _ = fs::rename(&path, &bad);
                note!(
                    "memgate: the ledger was unreadable ({e}); moved it to {} and started a new one",
                    bad.display()
                );
                Ledger::default()
            }),
            _ => Ledger::default(),
        }
    }

    fn save(&self, l: &mut Ledger) -> io::Result<()> {
        l.version = 1;
        let tmp = self.dir.join("ledger.json.tmp");
        fs::write(&tmp, serde_json::to_vec_pretty(l)?)?;
        fs::rename(&tmp, self.ledger_path())
    }
}

/// Kills what is left of a job whose memgate died (for example `kill -9`):
/// its process group and descendants. Skipped if the leader's pid now
/// belongs to another process, in which case the group is gone too.
fn reap_orphans(e: &Entry) {
    let (Some(pid), Some(start)) = (e.child_pid, e.child_start) else {
        return;
    };
    let procs = sys::processes();
    if let Some(leader) = procs.iter().find(|p| p.pid == pid) {
        if leader.start != start {
            return;
        }
    }
    let members = tree::members(&procs, pid);
    if !members.is_empty() {
        tree::signal(pid, &members, libc::SIGKILL);
        note!(
            "memgate: killed {} leftover process(es) of `{}`, whose memgate exited",
            members.len(),
            e.command
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::units::GIB;

    fn entry(id: u64, state: State) -> Entry {
        Entry {
            id,
            owner_pid: 1000 + id as i32,
            owner_start: 7,
            state,
            exclusive: false,
            command: format!("job {id}"),
            cwd: String::new(),
            queued_ms: id,
            started_ms: (state != State::Waiting).then_some(id * 10),
            reserve: 0,
            child_pid: None,
            child_start: None,
            rss: 0,
            peak: 0,
            kill_request: None,
            slots: 2,
            gpu: false,
            class: None,
        }
    }

    fn gpu_entry(id: u64, state: State) -> Entry {
        Entry {
            gpu: true,
            ..entry(id, state)
        }
    }

    fn ledger(entries: Vec<Entry>) -> Ledger {
        Ledger {
            next_id: entries.iter().map(|e| e.id).max().unwrap_or(0) + 1,
            entries,
            ..Default::default()
        }
    }

    const P: AdmitParams = AdmitParams {
        slots: 2,
        heavy_slots: 1,
        need: GIB,
        ramp_ms: 60_000,
        gpu_slots: 1,
    };

    #[test]
    fn second_gpu_job_waits_for_the_gpu_lane() {
        let l = ledger(vec![
            gpu_entry(1, State::Running),
            gpu_entry(2, State::Waiting),
        ]);
        assert_eq!(
            admit(&l, 2, 8 * GIB, &P, 0),
            Decision::Wait(WaitReason::GpuSlots {
                running: 1,
                slots: 1
            })
        );
        let two = AdmitParams { gpu_slots: 2, ..P };
        assert_eq!(admit(&l, 2, 8 * GIB, &two, 0), Decision::Admit);
    }

    #[test]
    fn gpu_job_still_takes_a_normal_slot() {
        let l = ledger(vec![
            entry(1, State::Running),
            entry(2, State::Running),
            gpu_entry(3, State::Waiting),
        ]);
        assert_eq!(
            admit(&l, 3, 8 * GIB, &P, 0),
            Decision::Wait(WaitReason::Slots {
                running: 2,
                slots: 2
            })
        );
    }

    #[test]
    fn cpu_jobs_ignore_the_gpu_lane() {
        let l = ledger(vec![gpu_entry(1, State::Running), entry(2, State::Waiting)]);
        assert_eq!(admit(&l, 2, 8 * GIB, &P, 0), Decision::Admit);
        // A GPU job being stopped still holds the lane until it is gone.
        let l = ledger(vec![
            gpu_entry(1, State::Killing),
            gpu_entry(2, State::Waiting),
        ]);
        assert!(matches!(
            admit(&l, 2, 8 * GIB, &P, 0),
            Decision::Wait(WaitReason::GpuSlots { .. })
        ));
    }

    #[test]
    fn entries_written_by_older_versions_are_not_gpu() {
        let old = r#"{"id":4,"owner_pid":1,"owner_start":2,"state":"running","command":"x","queued_ms":0}"#;
        let e: Entry = serde_json::from_str(old).unwrap();
        assert!(!e.gpu);
        assert_eq!(e.class, None);
        // And a new entry's extra field is ignored by a reader that lacks it
        // (serde's default for unknown fields), so both versions can share the file.
        let json = serde_json::to_string(&gpu_entry(5, State::Running)).unwrap();
        assert!(json.contains("\"gpu\":true"));
    }

    #[test]
    fn only_the_head_of_the_queue_is_admitted() {
        let l = ledger(vec![entry(3, State::Waiting), entry(5, State::Waiting)]);
        assert_eq!(admit(&l, 3, 8 * GIB, &P, 0), Decision::Admit);
        assert_eq!(
            admit(&l, 5, 8 * GIB, &P, 0),
            Decision::Wait(WaitReason::Queue { ahead: 1 })
        );
    }

    #[test]
    fn slots_limit_running_jobs() {
        let l = ledger(vec![
            entry(1, State::Running),
            entry(2, State::Killing),
            entry(3, State::Waiting),
        ]);
        assert_eq!(
            admit(&l, 3, 8 * GIB, &P, 0),
            Decision::Wait(WaitReason::Slots {
                running: 2,
                slots: 2
            })
        );
        let p3 = AdmitParams { slots: 3, ..P };
        assert_eq!(admit(&l, 3, 8 * GIB, &p3, 0), Decision::Admit);
    }

    #[test]
    fn exclusive_runs_alone_both_ways() {
        let mut x = entry(2, State::Waiting);
        x.exclusive = true;
        let l = ledger(vec![entry(1, State::Running), x.clone()]);
        assert_eq!(
            admit(&l, 2, 8 * GIB, &P, 0),
            Decision::Wait(WaitReason::NeedsExclusive { running: 1 })
        );
        let l = ledger(vec![x.clone()]);
        assert_eq!(admit(&l, 2, 8 * GIB, &P, 0), Decision::Admit);

        x.state = State::Running;
        x.started_ms = Some(0);
        let l = ledger(vec![x, entry(3, State::Waiting)]);
        assert_eq!(
            admit(&l, 3, 8 * GIB, &P, 0),
            Decision::Wait(WaitReason::ExclusiveRunning)
        );
    }

    #[test]
    fn reservations_of_ramping_jobs_count_against_available() {
        let mut r = entry(1, State::Running);
        r.started_ms = Some(1_000);
        r.reserve = 6 * GIB;
        r.rss = 2 * GIB;
        let mut w = entry(2, State::Waiting);
        w.reserve = 0;
        let l = ledger(vec![r, w]);
        // 4 GB of job 1's reservation is still unused: 8 - 4 = 4 < 6 needed.
        let p = AdmitParams { need: 6 * GIB, ..P };
        assert_eq!(
            admit(&l, 2, 8 * GIB, &p, 2_000),
            Decision::Wait(WaitReason::Memory {
                available: 4 * GIB,
                need: 6 * GIB
            })
        );
        // After the ramp window the reservation no longer counts.
        assert_eq!(admit(&l, 2, 8 * GIB, &p, 61_000), Decision::Admit);
        // A job's own reservation raises what it needs free.
        let mut l2 = l.clone();
        l2.get_mut(2).unwrap().reserve = 10 * GIB;
        assert_eq!(
            admit(&l2, 2, 8 * GIB, &p, 61_000),
            Decision::Wait(WaitReason::Memory {
                available: 8 * GIB,
                need: 10 * GIB
            })
        );
    }

    #[test]
    fn outstanding_is_reservation_minus_rss_while_ramping() {
        let mut e = entry(1, State::Running);
        e.started_ms = Some(0);
        e.reserve = 5;
        e.rss = 2;
        assert_eq!(outstanding(&e, 10, 100), 3);
        assert_eq!(outstanding(&e, 100, 100), 0);
        e.rss = 9;
        assert_eq!(outstanding(&e, 10, 100), 0);
    }

    #[test]
    fn pressure_kills_the_newest_job_one_at_a_time() {
        let mut l = ledger(vec![
            entry(1, State::Running),
            entry(2, State::Running),
            entry(3, State::Waiting),
        ]);
        l.get_mut(1).unwrap().started_ms = Some(500);
        l.get_mut(2).unwrap().started_ms = Some(100);
        assert_eq!(
            pressure_victim(&l, 10_000, 3_000, 60_000),
            Some(1),
            "admitted last"
        );

        l.get_mut(1).unwrap().kill_request = Some("low".into());
        assert_eq!(
            pressure_victim(&l, 10_000, 3_000, 60_000),
            None,
            "a kill is pending"
        );
        l.get_mut(1).unwrap().kill_request = None;
        l.get_mut(1).unwrap().state = State::Killing;
        assert_eq!(
            pressure_victim(&l, 10_000, 3_000, 60_000),
            None,
            "a kill is under way"
        );

        l.entries.retain(|e| e.id != 1);
        l.last_pressure_kill_ms = 9_000;
        assert_eq!(pressure_victim(&l, 10_000, 3_000, 60_000), None, "settling");
        assert_eq!(pressure_victim(&l, 12_000, 3_000, 60_000), Some(2));

        let only_waiting = ledger(vec![entry(3, State::Waiting)]);
        assert_eq!(pressure_victim(&only_waiting, 10_000, 0, 60_000), None);
    }

    fn of(class: Class, id: u64, state: State) -> Entry {
        Entry {
            class: Some(class),
            ..entry(id, state)
        }
    }

    #[test]
    fn light_jobs_pass_a_waiting_heavy_one() {
        use Class::{Heavy, Light};
        let p = AdmitParams { slots: 4, ..P };
        let l = ledger(vec![
            of(Heavy, 1, State::Running),
            of(Heavy, 2, State::Waiting),
            of(Light, 3, State::Waiting),
            of(Light, 4, State::Waiting),
        ]);
        let slots = |running, slots| Decision::Wait(WaitReason::HeavySlots { running, slots });
        assert_eq!(admit(&l, 2, 8 * GIB, &p, 0), slots(1, 1));
        assert_eq!(admit(&l, 3, 8 * GIB, &p, 0), Decision::Admit);
        assert_eq!(
            admit(&l, 4, 8 * GIB, &p, 0),
            Decision::Wait(WaitReason::Queue { ahead: 1 }),
            "FIFO among light jobs"
        );
        let two = AdmitParams {
            heavy_slots: 2,
            ..p
        };
        assert_eq!(admit(&l, 2, 8 * GIB, &two, 0), Decision::Admit);

        // An exclusive job is passed by nobody.
        let mut l = l;
        l.get_mut(2).unwrap().exclusive = true;
        assert!(matches!(
            admit(&l, 3, 8 * GIB, &p, 0),
            Decision::Wait(WaitReason::Queue { ahead: 1 })
        ));
        // With one slot there is one queue.
        l.get_mut(2).unwrap().exclusive = false;
        l.entries.remove(0);
        let one = AdmitParams { slots: 1, ..P };
        assert_eq!(
            admit(&l, 3, 8 * GIB, &one, 0),
            Decision::Wait(WaitReason::Queue { ahead: 1 })
        );
    }

    #[test]
    fn light_jobs_make_room_for_a_heavy_one() {
        use Class::{Heavy, Light};
        let p = AdmitParams { slots: 3, ..P };
        let mut l = ledger(vec![
            of(Light, 1, State::Running),
            of(Heavy, 2, State::Waiting),
            of(Light, 3, State::Waiting),
        ]);
        assert_eq!(admit(&l, 3, 8 * GIB, &p, 0), Decision::Admit);
        // It has waited long, so it must be short of memory.
        let late = HEAVY_PATIENCE_MS + 2;
        let next = Decision::Wait(WaitReason::HeavyNext);
        assert_eq!(admit(&l, 3, 8 * GIB, &p, late), next);
        assert_eq!(admit(&l, 2, 8 * GIB, &p, late), Decision::Admit);
        // With nothing running, holding light jobs back would free nothing.
        l.get_mut(1).unwrap().state = State::Waiting;
        assert_eq!(admit(&l, 1, 8 * GIB, &p, late), Decision::Admit);
        // The last free slot is kept for it right away.
        l.get_mut(1).unwrap().state = State::Running;
        let two = AdmitParams { slots: 2, ..P };
        assert_eq!(admit(&l, 3, 8 * GIB, &two, 0), next);
        assert_eq!(admit(&l, 2, 8 * GIB, &two, 0), Decision::Admit);
    }

    #[test]
    fn entries_without_a_class_are_guessed() {
        let mut e = entry(1, State::Waiting);
        let ramp = 60_000;
        assert_eq!(e.class_at(0, ramp), Class::Light);
        e.reserve = 6 * GIB;
        assert_eq!(e.class_at(0, ramp), Class::Heavy);
        e.state = State::Running;
        e.started_ms = Some(0);
        e.peak = GIB;
        assert_eq!(e.class_at(ramp - 1, ramp), Class::Heavy, "may still grow");
        assert_eq!(e.class_at(ramp, ramp), Class::Light, "stayed small");
        e.peak = 9 * GIB;
        assert_eq!(e.class_at(ramp, ramp), Class::Heavy);
        e.class = Some(Class::Light);
        assert_eq!(e.class_at(ramp, ramp), Class::Light);
    }

    #[test]
    fn pressure_kills_light_jobs_before_heavy_ones() {
        let mut l = ledger(vec![
            of(Class::Light, 1, State::Running),
            of(Class::Light, 2, State::Running),
            of(Class::Heavy, 3, State::Running),
        ]);
        assert_eq!(pressure_victim(&l, 10_000, 0, 0), Some(2));
        l.entries.retain(|e| e.id == 3);
        assert_eq!(pressure_victim(&l, 10_000, 0, 0), Some(3));
    }

    #[test]
    fn slots_disagreement_is_found() {
        let mut l = ledger(vec![
            entry(1, State::Running),
            entry(2, State::Waiting),
            entry(3, State::Waiting),
        ]);
        for e in &mut l.entries {
            e.class = Some(Class::Light);
        }
        l.get_mut(2).unwrap().slots = 4;
        l.get_mut(3).unwrap().slots = 0;
        assert_eq!(l.other_slots(2, 3), vec![4]);
        assert_eq!(l.other_slots(4, 2), vec![2]);
        assert_eq!(l.other_slots(2, 2), Vec::<usize>::new());
        assert_eq!(l.other_slots(3, 99), vec![2, 4]);
        l.get_mut(2).unwrap().class = None;
        assert_eq!(l.other_slots(3, 99), vec![2], "older versions don't count");
    }

    #[test]
    fn stale_entries_are_removed() {
        let mut l = ledger(vec![
            entry(1, State::Running),
            entry(2, State::Waiting),
            entry(3, State::Running),
        ]);
        // Owner of 1 is dead; owner of 3 has a reused pid (other start time).
        let alive = |pid: i32, start: u64| pid == 1002 || (pid == 1003 && start == 8);
        let gone = l.remove_stale(&alive);
        assert_eq!(gone.iter().map(|e| e.id).collect::<Vec<_>>(), vec![1, 3]);
        assert_eq!(l.entries.len(), 1);
        assert_eq!(l.entries[0].id, 2);
    }

    #[test]
    fn store_round_trip_and_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("state")).unwrap();
        let me = std::process::id() as i32;
        let mut dead = std::process::Command::new("true").spawn().unwrap();
        let dead_pid = dead.id() as i32;
        dead.wait().unwrap();

        store
            .with(|l| {
                let mut a = entry(1, State::Running);
                a.owner_pid = me;
                a.owner_start = sys::self_start();
                let mut b = entry(2, State::Waiting);
                b.owner_pid = dead_pid;
                l.entries = vec![a, b];
                l.next_id = 3;
            })
            .unwrap();
        let l = store.read().unwrap();
        assert_eq!(l.version, 1);
        assert_eq!(l.next_id, 3);
        assert_eq!(l.entries.len(), 1, "the dead owner's entry is gone");
        assert_eq!(l.entries[0].owner_pid, me);

        // A corrupt file is set aside, not fatal.
        fs::write(store.dir().join("ledger.json"), b"{not json").unwrap();
        assert_eq!(store.read().unwrap().entries.len(), 0);
        assert!(store.dir().join("ledger.json.corrupt").exists());
    }
}
