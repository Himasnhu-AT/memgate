//! The hang gate: stops a job before a runaway GPU job or a wedged machine
//! takes the whole Mac down. See the README ("Hang gate").
//!
//! Three watchers, all cheap and all acting only on the job's own process
//! tree:
//! - the kernel log: macOS prints "PID n may be leaking IOGPUResource
//!   (count=c)" while a process leaks GPU resources; one "log stream" child
//!   per memgate process reads those lines (event driven, no polling);
//! - a stall detector: a thread at the highest quality of service ticks every
//!   250 ms; a tick that arrives seconds late means the machine is hanging;
//! - a growth guard: a GPU job whose memory balloons is runaway.
//!
//! The watchers only post a reason; the job loop (job.rs) does the killing.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::ops::Deref;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::config::Settings;
use crate::sys::{self, Proc};
use crate::units::{fmt_dur, fmt_size};
use crate::{signals, tree};

/// How often the stall monitor ticks.
pub const TICK: Duration = Duration::from_millis(250);
/// A tick later than this is logged as a near miss.
pub const NEAR_MISS: Duration = Duration::from_secs(1);
/// Stalls this far apart (or closer) count as consecutive.
pub const STALL_MEMORY: Duration = Duration::from_secs(60);
/// SIGTERM-to-SIGKILL time for a hang kill, at most: the machine may be dying.
pub const HANG_GRACE: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Leak {
    pub pid: i32,
    pub count: u64,
}

/// Parses a kernel log line (ndjson or plain) reporting a leaking GPU
/// process: "... PID 22167 may be leaking IOGPUResource (count=400000)".
/// The PID and count come from the message text: in an ndjson record the
/// "processID" field is the kernel's, not the leaker's.
pub fn parse_leak(line: &str) -> Option<Leak> {
    if !line.contains("leaking IOGPUResource") {
        return None;
    }
    let digits = |s: &str| -> Option<u64> {
        let n: String = s.chars().take_while(char::is_ascii_digit).collect();
        n.parse().ok()
    };
    let pid = line
        .match_indices("PID ")
        .find_map(|(i, _)| digits(&line[i + 4..]))?;
    let count = digits(&line[line.find("count=")? + 6..])?;
    Some(Leak {
        pid: i32::try_from(pid).ok()?,
        count,
    })
}

/// Whether process `pid` belongs to the job led by `leader`: the leader, its
/// process group, or a descendant of either.
pub fn in_tree(pid: i32, leader: i32, procs: &[Proc]) -> bool {
    tree::members(procs, leader).iter().any(|p| p.pid == pid)
}

/// Whether a reported leak count is enough to kill the job.
pub fn leak_trips(count: u64, threshold: u64) -> bool {
    count >= threshold
}

/// Measures how late the monitor's ticks arrive.
#[derive(Debug)]
pub struct Lateness {
    last: Instant,
}

impl Lateness {
    pub fn new(now: Instant) -> Lateness {
        Lateness { last: now }
    }
    /// How much later than one TICK after the previous call this call is.
    pub fn tick(&mut self, now: Instant) -> Duration {
        let gap = now.saturating_duration_since(self.last);
        self.last = now;
        gap.saturating_sub(TICK)
    }
}

/// What to do about late ticks, for one job.
#[derive(Debug)]
pub struct StallPolicy {
    pub stall: Duration,
    pub gpu: bool,
    count: u32,
    last: Option<Instant>,
}

impl StallPolicy {
    pub fn new(stall: Duration, gpu: bool) -> StallPolicy {
        StallPolicy {
            stall,
            gpu,
            count: 0,
            last: None,
        }
    }
    /// True when the job should be killed for this tick's lateness: at the
    /// first stall for a GPU job, at the second (within `STALL_MEMORY`) otherwise.
    pub fn judge(&mut self, late: Duration, now: Instant) -> bool {
        if self.stall.is_zero() || late <= self.stall {
            return false;
        }
        if self
            .last
            .is_some_and(|l| now.saturating_duration_since(l) > STALL_MEMORY)
        {
            self.count = 0;
        }
        self.count += 1;
        self.last = Some(now);
        self.gpu || self.count >= 2
    }
}

/// Watches a GPU job's memory for growth faster than a limit.
#[derive(Debug)]
pub struct GrowthGuard {
    window: Duration,
    limit: u64,
    samples: VecDeque<(Instant, u64)>,
}

impl GrowthGuard {
    /// `limit` of 0 turns the guard off.
    pub fn new(limit: u64, window: Duration) -> GrowthGuard {
        GrowthGuard {
            window,
            limit,
            samples: VecDeque::new(),
        }
    }
    /// The growth within the window (from its lowest sample) if it is over the limit.
    pub fn observe(&mut self, now: Instant, bytes: u64) -> Option<u64> {
        if self.limit == 0 {
            return None;
        }
        self.samples.push_back((now, bytes));
        while self
            .samples
            .front()
            .is_some_and(|(t, _)| now.saturating_duration_since(*t) > self.window)
        {
            self.samples.pop_front();
        }
        let low = self.samples.iter().map(|s| s.1).min().unwrap_or(bytes);
        let growth = bytes.saturating_sub(low);
        (growth > self.limit).then_some(growth)
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// One job's watch: the watchers post a reason here and the job loop takes it.
pub struct Watch {
    leader: AtomicI32,
    trip: Mutex<Option<String>>,
    stall: Mutex<StallPolicy>,
    growth: Mutex<GrowthGuard>,
    gpu: bool,
    leak_threshold: u64,
    growth_limit: u64,
    growth_window: Duration,
}

impl Watch {
    /// The job's leader pid; leak reports are ignored until it is known.
    pub fn set_leader(&self, pid: i32) {
        self.leader.store(pid, Ordering::SeqCst);
    }

    fn post(&self, why: String) {
        let mut t = lock(&self.trip);
        if t.is_none() {
            *t = Some(why);
        }
    }

    /// The reason to kill the job, once.
    pub fn take(&self) -> Option<String> {
        lock(&self.trip).take()
    }

    /// Feeds a memory sample of the job's tree (GPU jobs only).
    pub fn observe_footprint(&self, now: Instant, bytes: u64) {
        if !self.gpu {
            return;
        }
        if let Some(growth) = lock(&self.growth).observe(now, bytes) {
            self.post(format!(
                "GPU memory runaway: the job grew by {} within {} (limit {} in {})",
                fmt_size(growth),
                fmt_dur(self.growth_window),
                fmt_size(self.growth_limit),
                fmt_dur(self.growth_window)
            ));
        }
    }
}

/// A job's subscription to the process-wide watchers; dropping it
/// unsubscribes, and the last one out stops the kernel-log child.
pub struct Guard(Arc<Watch>);

impl Deref for Guard {
    type Target = Watch;
    fn deref(&self) -> &Watch {
        &self.0
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        let mut h = lock(&HUB);
        h.subs.retain(|s| !Arc::ptr_eq(s, &self.0));
        if h.subs.is_empty() {
            if let Some(k) = h.klog.take() {
                k.stop.store(true, Ordering::SeqCst);
                let pid = k.pid.load(Ordering::SeqCst);
                if pid > 1 {
                    // SAFETY: plain signal to the log child memgate started.
                    unsafe { libc::kill(pid, libc::SIGTERM) };
                }
            }
        }
    }
}

struct Klog {
    stop: Arc<AtomicBool>,
    pid: Arc<AtomicI32>,
}

struct Hub {
    subs: Vec<Arc<Watch>>,
    stall_running: bool,
    klog: Option<Klog>,
}

static HUB: Mutex<Hub> = Mutex::new(Hub {
    subs: Vec::new(),
    stall_running: false,
    klog: None,
});

/// Starts watching for a job, if the hang gate is on.
pub fn subscribe(s: &Settings) -> Option<Guard> {
    if !s.hang_gate {
        return None;
    }
    let w = Arc::new(Watch {
        leader: AtomicI32::new(0),
        trip: Mutex::new(None),
        stall: Mutex::new(StallPolicy::new(s.stall, s.gpu)),
        growth: Mutex::new(GrowthGuard::new(s.gpu_growth, s.gpu_growth_window)),
        gpu: s.gpu,
        leak_threshold: s.gpu_leak_count,
        growth_limit: s.gpu_growth,
        growth_window: s.gpu_growth_window,
    });
    let mut h = lock(&HUB);
    h.subs.push(w.clone());
    if !h.stall_running && !s.stall.is_zero() {
        let started = std::thread::Builder::new()
            .name("memgate-stall".into())
            .spawn(stall_main)
            .is_ok();
        h.stall_running = started;
    }
    if h.klog.is_none() {
        h.klog = start_klog();
    }
    Some(Guard(w))
}

fn set_high_qos() {
    #[cfg(target_os = "macos")]
    // SAFETY: sets the calling thread's quality of service; no memory involved.
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE, 0);
    }
}

fn stall_main() {
    set_high_qos();
    // Test hook: make this thread late once, as a starved one would be.
    let test_stall = std::env::var("MEMGATE_TEST_STALL_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(Duration::from_millis);
    let mut lateness = Lateness::new(Instant::now());
    let mut resumes = signals::resumes();
    let mut n = 0u32;
    loop {
        std::thread::sleep(TICK);
        n += 1;
        if n == 4 {
            if let Some(d) = test_stall {
                std::thread::sleep(d);
            }
        }
        let now = Instant::now();
        let late = lateness.tick(now);
        if late > NEAR_MISS {
            // A SIGCONT handler may still be about to run on another thread:
            // give it a moment before deciding this gap was the machine's.
            std::thread::sleep(Duration::from_millis(100));
            lateness.tick(Instant::now());
        }
        let r = signals::resumes();
        if r != resumes {
            // Ctrl-Z and fg: the gap is ours, not the machine's.
            resumes = r;
            continue;
        }
        let subs = {
            let mut h = lock(&HUB);
            if h.subs.is_empty() {
                h.stall_running = false;
                return;
            }
            h.subs.clone()
        };
        if late > NEAR_MISS {
            note!(
                "memgate: hang gate: the system was unresponsive for {} (a stall over the limit kills the job)",
                fmt_dur(late)
            );
        }
        for s in subs {
            let mut p = lock(&s.stall);
            if p.judge(late, now) {
                let limit = p.stall;
                drop(p);
                s.post(format!(
                    "system stall: the hang monitor ran {} late (limit {})",
                    fmt_dur(late),
                    fmt_dur(limit)
                ));
            }
        }
    }
}

const PREDICATE: &str = "eventMessage CONTAINS \"leaking IOGPUResource\"";

fn spawn_log_stream() -> std::io::Result<Child> {
    Command::new("/usr/bin/log")
        .args(["stream", "--style", "ndjson", "--predicate", PREDICATE])
        // Ends by itself if memgate was killed and could not stop it; see respawn below.
        .args(["--timeout", "30m"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        // Its own group: Ctrl-C reaches memgate, which stops it explicitly.
        .process_group(0)
        .spawn()
}

/// Starts the kernel-log source: a file named by MEMGATE_FAKE_KLOG (tests),
/// else `log stream` on macOS.
fn start_klog() -> Option<Klog> {
    let stop = Arc::new(AtomicBool::new(false));
    let pid = Arc::new(AtomicI32::new(0));
    if let Ok(path) = std::env::var("MEMGATE_FAKE_KLOG") {
        // Only lines appended from now on count, like a live stream.
        let mut f = File::open(&path).ok()?;
        f.seek(SeekFrom::End(0)).ok()?;
        let stop2 = stop.clone();
        std::thread::Builder::new()
            .name("memgate-klog".into())
            .spawn(move || fake_reader(f, stop2))
            .ok()?;
        return Some(Klog { stop, pid });
    }
    if !cfg!(target_os = "macos") {
        return None;
    }
    let child = match spawn_log_stream() {
        Ok(c) => c,
        Err(e) => {
            note!("memgate: hang gate: cannot start the kernel log watcher ({e}); the GPU leak check is off");
            return None;
        }
    };
    pid.store(child.id() as i32, Ordering::SeqCst);
    let (stop2, pid2) = (stop.clone(), pid.clone());
    std::thread::Builder::new()
        .name("memgate-klog".into())
        .spawn(move || real_reader(child, stop2, pid2))
        .ok()?;
    Some(Klog { stop, pid })
}

fn fake_reader(f: File, stop: Arc<AtomicBool>) {
    let mut r = BufReader::new(f);
    let mut buf = String::new();
    while !stop.load(Ordering::SeqCst) {
        match r.read_line(&mut buf) {
            Ok(n) if n > 0 && buf.ends_with('\n') => {
                dispatch(&buf);
                buf.clear();
            }
            _ => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

fn real_reader(mut child: Child, stop: Arc<AtomicBool>, pid: Arc<AtomicI32>) {
    loop {
        let started = Instant::now();
        if let Some(out) = child.stdout.take() {
            for line in BufReader::new(out).lines() {
                match line {
                    Ok(l) => dispatch(&l),
                    Err(_) => break,
                }
            }
        }
        let _ = child.wait();
        if stop.load(Ordering::SeqCst) {
            return;
        }
        if started.elapsed() < Duration::from_secs(2) {
            note!("memgate: hang gate: the kernel log watcher stopped right away; the GPU leak check is off");
            return;
        }
        // The stream ended (its own timeout): start another.
        child = match spawn_log_stream() {
            Ok(c) => c,
            Err(_) => return,
        };
        pid.store(child.id() as i32, Ordering::SeqCst);
        if stop.load(Ordering::SeqCst) {
            // SAFETY: plain signal to the log child memgate started.
            unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
        }
    }
}

/// Handles one kernel-log line: posts to every job whose tree holds the leaker.
fn dispatch(line: &str) {
    let Some(leak) = parse_leak(line) else {
        return;
    };
    let subs = lock(&HUB).subs.clone();
    // Listed fresh: the leaker is often a process that started moments ago.
    let procs = sys::processes();
    for s in subs {
        let leader = s.leader.load(Ordering::SeqCst);
        if leader > 1
            && leak_trips(leak.count, s.leak_threshold)
            && in_tree(leak.pid, leader, &procs)
        {
            s.post(format!(
                "GPU resource leak reported by the kernel, count={} (pid {})",
                leak.count, leak.pid
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINE: &str = "(IOGPUFamily) IOReturn IOGPUDevice::new_resource(...): PID 22167 may be leaking IOGPUResource (count=400000)";

    fn p(pid: i32, ppid: i32, pgid: i32) -> Proc {
        Proc {
            pid,
            ppid,
            pgid,
            rss: 0,
            start: 1,
        }
    }

    #[test]
    fn parse_leak_reads_the_plain_kernel_line() {
        assert_eq!(
            parse_leak(LINE),
            Some(Leak {
                pid: 22167,
                count: 400000
            })
        );
    }

    #[test]
    fn parse_leak_reads_an_ndjson_record() {
        let nd = format!(
            r#"{{"traceID":1,"processID":0,"messageType":"Default","eventMessage":"{}","processImagePath":"/kernel"}}"#,
            LINE
        );
        assert_eq!(
            parse_leak(&nd),
            Some(Leak {
                pid: 22167,
                count: 400000
            })
        );
    }

    #[test]
    fn parse_leak_ignores_other_lines() {
        assert_eq!(
            parse_leak("Filtering the log data using \"eventMessage CONTAINS ...\""),
            None
        );
        assert_eq!(parse_leak("PID 12 exited"), None);
        assert_eq!(
            parse_leak("PID x may be leaking IOGPUResource (count=5)"),
            None
        );
        assert_eq!(parse_leak("PID 7 may be leaking IOGPUResource"), None);
        assert_eq!(parse_leak(""), None);
    }

    #[test]
    fn in_tree_matches_leader_descendants_and_group_but_not_strangers() {
        let procs = [
            p(100, 1, 100),
            p(101, 100, 100),
            p(102, 101, 102),
            p(200, 1, 200),
        ];
        assert!(in_tree(100, 100, &procs));
        assert!(in_tree(102, 100, &procs), "grandchild in its own group");
        assert!(!in_tree(200, 100, &procs), "unrelated process");
        assert!(!in_tree(999, 100, &procs), "unknown pid");
    }

    #[test]
    fn leak_threshold_is_inclusive() {
        assert!(leak_trips(400_000, 400_000));
        assert!(leak_trips(900_000, 400_000));
        assert!(!leak_trips(399_999, 400_000));
    }

    #[test]
    fn lateness_is_the_gap_beyond_one_tick() {
        let t0 = Instant::now();
        let mut l = Lateness::new(t0);
        assert_eq!(l.tick(t0 + TICK), Duration::ZERO);
        assert_eq!(
            l.tick(t0 + TICK * 2 + Duration::from_millis(40)),
            Duration::from_millis(40)
        );
        // Re-based after a late tick: the next on-time tick is on time.
        assert_eq!(
            l.tick(t0 + TICK * 3 + Duration::from_millis(40)),
            Duration::ZERO
        );
        // A tick earlier than expected is not late.
        assert_eq!(
            l.tick(t0 + TICK * 3 + Duration::from_millis(50)),
            Duration::ZERO
        );
    }

    #[test]
    fn gpu_job_is_killed_on_the_first_stall() {
        let t0 = Instant::now();
        let mut s = StallPolicy::new(Duration::from_secs(3), true);
        assert!(
            !s.judge(Duration::from_secs(3), t0),
            "exactly the limit is not over it"
        );
        assert!(s.judge(Duration::from_millis(3001), t0));
    }

    #[test]
    fn cpu_job_survives_one_stall_but_not_a_second_one_soon_after() {
        let t0 = Instant::now();
        let mut s = StallPolicy::new(Duration::from_secs(3), false);
        let big = Duration::from_secs(5);
        assert!(!s.judge(big, t0), "first stall");
        assert!(!s.judge(Duration::ZERO, t0 + Duration::from_secs(1)));
        assert!(
            s.judge(big, t0 + Duration::from_secs(20)),
            "second stall within a minute"
        );
    }

    #[test]
    fn cpu_job_forgets_a_stall_after_a_quiet_minute() {
        let t0 = Instant::now();
        let mut s = StallPolicy::new(Duration::from_secs(3), false);
        let big = Duration::from_secs(5);
        assert!(!s.judge(big, t0));
        assert!(
            !s.judge(big, t0 + STALL_MEMORY + Duration::from_secs(1)),
            "counted as a first stall again"
        );
        assert!(s.judge(big, t0 + STALL_MEMORY + Duration::from_secs(2)));
    }

    #[test]
    fn zero_stall_limit_disables_the_detector() {
        let t0 = Instant::now();
        let mut s = StallPolicy::new(Duration::ZERO, true);
        assert!(!s.judge(Duration::from_secs(600), t0));
    }

    #[test]
    fn growth_over_the_limit_in_the_window_is_reported() {
        let t0 = Instant::now();
        let gb = 1u64 << 30;
        let mut g = GrowthGuard::new(2 * gb, Duration::from_secs(10));
        assert_eq!(g.observe(t0, gb), None);
        assert_eq!(g.observe(t0 + Duration::from_secs(5), 2 * gb), None);
        assert_eq!(g.observe(t0 + Duration::from_secs(8), 4 * gb), Some(3 * gb));
    }

    #[test]
    fn slow_growth_and_old_samples_are_not_runaway() {
        let t0 = Instant::now();
        let gb = 1u64 << 30;
        let mut g = GrowthGuard::new(2 * gb, Duration::from_secs(10));
        for i in 0..10u64 {
            // 1 GB every 5 s: 2 GB per 10 s is at the limit, not over it.
            assert_eq!(
                g.observe(t0 + Duration::from_secs(5 * i), gb * (1 + i)),
                None,
                "step {i}"
            );
        }
        // A job that dropped memory and grows again is measured from the low point.
        let mut g = GrowthGuard::new(2 * gb, Duration::from_secs(10));
        assert_eq!(g.observe(t0, 8 * gb), None);
        assert_eq!(g.observe(t0 + Duration::from_secs(1), gb), None);
        assert_eq!(g.observe(t0 + Duration::from_secs(2), 2 * gb), None);
        assert_eq!(g.observe(t0 + Duration::from_secs(3), 4 * gb), Some(3 * gb));
    }

    #[test]
    fn zero_growth_limit_disables_the_guard() {
        let t0 = Instant::now();
        let mut g = GrowthGuard::new(0, Duration::from_secs(10));
        assert_eq!(g.observe(t0, 0), None);
        assert_eq!(g.observe(t0 + Duration::from_secs(1), 1 << 40), None);
    }
}
