//! End-to-end tests of the memgate binary. Each test gets its own state
//! directory and fakes the machine's memory, so results don't depend on the
//! machine running them and tests can run in parallel.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;
use tempfile::TempDir;

const TIMEOUT: Duration = Duration::from_secs(30);

struct Env {
    dir: TempDir,
}

impl Env {
    fn new() -> Env {
        let env = Env {
            dir: tempfile::tempdir().unwrap(),
        };
        env.set_available_mb(32_768);
        env
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn set_available_mb(&self, mb: u64) {
        let tmp = self.path("available.tmp");
        fs::write(&tmp, mb.to_string()).unwrap();
        fs::rename(tmp, self.path("available")).unwrap();
    }

    /// A memgate command with test settings: 64 GB of fake RAM, fast polling,
    /// no memory thresholds unless a test sets them.
    fn memgate(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_memgate"));
        for (k, _) in std::env::vars() {
            let cargo = [
                "CARGO_BUILD_JOBS",
                "CARGO_INCREMENTAL",
                "RUST_TEST_THREADS",
                "NEXTEST_TEST_THREADS",
            ];
            if k.starts_with("MEMGATE_")
                || k.starts_with("MEMGUARD_")
                || cargo.contains(&k.as_str())
            {
                c.env_remove(k);
            }
        }
        c.current_dir(self.dir.path())
            .env("MEMGATE_STATE_DIR", self.path("state"))
            .env("MEMGATE_CONFIG", self.path("no-config.toml"))
            .env("MEMGATE_TEST_TOTAL_MB", "65536")
            .env("MEMGATE_TEST_AVAILABLE_FILE", self.path("available"))
            .env("MEMGATE_POLL_MS", "50")
            .env("MEMGATE_START_GB", "0")
            .env("MEMGATE_RESERVE_GB", "0")
            .env("MEMGATE_FLOOR_GB", "1M")
            .env("MEMGATE_GRACE_SECS", "2")
            // On by default on macOS; tests that exercise it turn it on (hang_memgate).
            .env("MEMGATE_HANG_GATE", "0")
            .stdin(Stdio::null());
        c
    }

    /// A memgate command with the hang gate on and the kernel log replaced by
    /// a file (created empty) that the test appends lines to.
    fn hang_memgate(&self) -> Command {
        let klog = self.path("klog");
        if !klog.exists() {
            fs::write(&klog, "").unwrap();
        }
        let mut c = self.memgate();
        c.env("MEMGATE_HANG_GATE", "1")
            .env("MEMGATE_FAKE_KLOG", klog);
        c
    }

    fn klog_append(&self, line: &str) {
        let mut f = fs::OpenOptions::new()
            .append(true)
            .open(self.path("klog"))
            .unwrap();
        writeln!(f, "{line}").unwrap();
    }

    fn spawn_cmd(&self, mut c: Command, args: &[&str]) -> Child {
        c.args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    fn run(&self, args: &[&str]) -> Output {
        let child = self
            .memgate()
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        finish(child)
    }

    fn spawn(&self, args: &[&str]) -> Child {
        self.memgate()
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    fn status(&self) -> Value {
        let out = self.run(&["status", "--json"]);
        assert!(out.status.success(), "{}", stderr(&out));
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn wait_status(&self, what: &str, cond: impl Fn(&Value) -> bool) -> Value {
        let t0 = Instant::now();
        loop {
            let v = self.status();
            if cond(&v) {
                return v;
            }
            assert!(t0.elapsed() < TIMEOUT, "timed out waiting for {what}: {v}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn running(&self, n: usize) -> Value {
        self.wait_status(&format!("{n} running"), |v| {
            v["running"].as_array().unwrap().len() == n
        })
    }

    fn queued(&self, n: usize) -> Value {
        self.wait_status(&format!("{n} queued"), |v| {
            v["queued"].as_array().unwrap().len() == n
        })
    }

    fn log(&self) -> Vec<String> {
        fs::read_to_string(self.path("log"))
            .unwrap_or_default()
            .lines()
            .map(String::from)
            .collect()
    }
}

/// Waits for a child with a timeout, collecting its output.
fn finish(mut child: Child) -> Output {
    let t0 = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if t0.elapsed() > TIMEOUT {
            let _ = child.kill();
            panic!("memgate did not finish within {TIMEOUT:?}");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    child.wait_with_output().unwrap()
}

fn code(out: &Output) -> i32 {
    out.status.code().unwrap_or(-1)
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// The allocation helper (examples/alloc.rs), built by `cargo test`.
fn alloc() -> String {
    let p = Path::new(env!("CARGO_BIN_EXE_memgate"))
        .parent()
        .unwrap()
        .join("examples")
        .join("alloc");
    assert!(
        p.exists(),
        "{} is missing; run the whole suite with `cargo test` (it builds examples)",
        p.display()
    );
    p.display().to_string()
}

fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks for existence.
    unsafe { libc::kill(pid, 0) == 0 }
}

/// Waits for `pid` to be gone (reaped by init), failing after a few seconds.
fn assert_gone(pid: i32) {
    let t0 = Instant::now();
    while alive(pid) {
        assert!(
            t0.elapsed() < Duration::from_secs(5),
            "process {pid} outlived its job"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn read_pid(path: &Path) -> i32 {
    let t0 = Instant::now();
    loop {
        if let Some(pid) = fs::read_to_string(path)
            .ok()
            .and_then(|s| s.trim().parse().ok())
        {
            return pid;
        }
        assert!(t0.elapsed() < TIMEOUT, "no pid in {}", path.display());
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The most jobs in the log ("start"/"end" lines) that overlapped.
fn max_overlap(log: &[String]) -> usize {
    let (mut now, mut max) = (0usize, 0usize);
    for line in log {
        if line.starts_with("start") {
            now += 1;
            max = max.max(now);
        } else if line.starts_with("end") {
            now -= 1;
        }
    }
    max
}

const LOGGED_JOB: &str = "echo start >> log; sleep 0.3; echo end >> log";

#[test]
fn exit_code_passes_through() {
    let env = Env::new();
    assert_eq!(code(&env.run(&["run", "--", "sh", "-c", "exit 7"])), 7);
    assert_eq!(
        code(&env.run(&["--", "sh", "-c", "exit 3"])),
        3,
        "shorthand"
    );
    assert_eq!(code(&env.run(&["true"])), 0, "shorthand without --");
    let out = env.run(&["run", "--", "definitely-not-a-command-xyz"]);
    assert_eq!(code(&out), 127);
    assert!(stderr(&out).contains("cannot run"), "{}", stderr(&out));
    assert!(stderr(&out).contains("sh -c"), "{}", stderr(&out));
    // The child sees the cargo defaults, but not over values already set.
    let out = env
        .memgate()
        .env("CARGO_BUILD_JOBS", "3")
        .args([
            "run",
            "--test-threads",
            "2",
            "--",
            "sh",
            "-c",
            "echo $CARGO_BUILD_JOBS $RUST_TEST_THREADS $CARGO_INCREMENTAL",
        ])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "3 2 0");
    let out = env
        .memgate()
        .args([
            "run",
            "--no-env",
            "--",
            "sh",
            "-c",
            "echo ${CARGO_INCREMENTAL:-unset}",
        ])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "unset");
}

#[test]
fn gpu_jobs_take_turns_on_the_gpu_lane() {
    let env = Env::new();
    let job = "echo start >> log; sleep 0.8; echo end >> log";
    // Three normal slots are free, so only the GPU lane can make the second wait.
    let a = env.spawn(&["run", "--slots", "3", "--gpu", "--", "sh", "-c", job]);
    env.running(1);
    // The second one is marked as a GPU job by the environment instead of the flag.
    let b = env
        .memgate()
        .env("MEMGATE_GPU", "1")
        .args(["run", "--slots", "3", "--", "sh", "-c", job])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let v = env.queued(1);
    assert_eq!(v["running"][0]["gpu"], true);
    assert_eq!(v["queued"][0]["gpu"], true);
    assert_eq!(v["settings"]["gpu_slots"], 1);
    assert_eq!(v["settings"]["gpu_running"], 1);
    let text = env.run(&["status"]);
    let text = String::from_utf8_lossy(&text.stdout).into_owned();
    assert!(
        text.contains("GPU     1 of 1 in use") && text.contains("[gpu]"),
        "{text}"
    );

    assert_eq!(code(&finish(a)), 0);
    let out = finish(b);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert!(
        stderr(&out).contains("1 of 1 GPU slots busy"),
        "{}",
        stderr(&out)
    );
    assert_eq!(max_overlap(&env.log()), 1, "{:?}", env.log());
}

#[test]
fn gpu_slots_setting_lets_more_gpu_jobs_run_together() {
    let env = Env::new();
    let job = "echo start >> log; sleep 0.8; echo end >> log";
    let args = [
        "run",
        "--slots",
        "3",
        "--gpu",
        "--gpu-slots",
        "2",
        "--",
        "sh",
        "-c",
        job,
    ];
    let a = env.spawn(&args);
    let b = env.spawn(&args);
    env.running(2);
    assert_eq!(code(&finish(a)), 0);
    assert_eq!(code(&finish(b)), 0);
    assert_eq!(max_overlap(&env.log()), 2);
}

#[test]
fn killed_at_the_time_limit() {
    let env = Env::new();
    let t0 = Instant::now();
    let script = "sleep 300 & echo $! > bg.pid; wait";
    let out = env.run(&["run", "--max-secs", "1", "--", "sh", "-c", script]);
    assert_eq!(code(&out), 137, "{}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains("over the time limit of 1.0s"), "{err}");
    assert!(err.contains("killed at its time limit"), "{err}");
    assert!(t0.elapsed() < Duration::from_secs(10));
    assert_gone(read_pid(&env.path("bg.pid")));
    env.running(0);
    // 0 means no limit, and a job that finishes in time is untouched.
    assert_eq!(code(&env.run(&["run", "--max-secs", "0", "--", "true"])), 0);
    assert_eq!(
        code(&env.run(&["run", "--max-secs", "30", "--", "true"])),
        0
    );
}

#[test]
fn killed_at_the_rss_cap() {
    let env = Env::new();
    let t0 = Instant::now();
    let out = env.run(&["run", "--max-gb", "20M", "--", &alloc(), "64", "30"]);
    assert_eq!(code(&out), 137, "{}", stderr(&out));
    let err = stderr(&out);
    assert!(err.contains("over the cap of 20 MB"), "{err}");
    assert!(err.contains("peak"), "{err}");
    assert!(
        err.contains("memgate run --heavy -- "),
        "says what to do: {err}"
    );
    assert!(err.contains("memgate guide"), "{err}");
    assert!(t0.elapsed() < Duration::from_secs(10));
}

#[test]
fn quiet_keeps_only_the_kill_reason() {
    let env = Env::new();
    let out = env.run(&["run", "-q", "--", "true"]);
    assert_eq!(code(&out), 0);
    assert_eq!(stderr(&out), "");
    let out = env.run(&["run", "-q", "--max-gb", "20M", "--", &alloc(), "64", "30"]);
    assert_eq!(code(&out), 137);
    let err = stderr(&out);
    assert!(err.contains("killing") && !err.contains("peak"), "{err}");
}

#[test]
fn no_orphans_after_a_cap_kill() {
    let env = Env::new();
    let script = format!("sleep 300 & echo $! > bg.pid; exec {} 64 30", alloc());
    let out = env.run(&["run", "--max-gb", "20M", "--", "sh", "-c", &script]);
    assert_eq!(code(&out), 137, "{}", stderr(&out));
    assert_gone(read_pid(&env.path("bg.pid")));
}

#[test]
fn no_orphans_after_ctrl_c() {
    let env = Env::new();
    // The foreground sleep dies of the forwarded SIGINT, and so does sh. The
    // background sleep was started with SIGINT ignored (non-interactive sh
    // does that), so it would outlive the job without memgate's sweep.
    let child = env.spawn(&[
        "run",
        "--",
        "sh",
        "-c",
        "sleep 300 & echo $! > bg.pid; sleep 300",
    ]);
    let bg = read_pid(&env.path("bg.pid"));
    env.running(1);
    // SAFETY: plain kill.
    unsafe { libc::kill(child.id() as i32, libc::SIGINT) };
    let out = finish(child);
    assert_eq!(code(&out), 130, "{}", stderr(&out));
    assert_gone(bg);
    env.running(0);
}

#[test]
fn signal_escalates_to_sigkill_after_the_grace_period() {
    let env = Env::new();
    // The whole tree ignores SIGINT.
    let script = "trap '' INT; sleep 300 & echo $! > bg.pid; wait";
    let child = env.spawn(&["run", "--grace-secs", "1", "--", "sh", "-c", script]);
    let bg = read_pid(&env.path("bg.pid"));
    env.running(1);
    let t0 = Instant::now();
    // SAFETY: plain kill.
    unsafe { libc::kill(child.id() as i32, libc::SIGINT) };
    let out = finish(child);
    assert_eq!(code(&out), 137, "{}", stderr(&out));
    let took = t0.elapsed();
    assert!(
        took >= Duration::from_millis(900) && took < Duration::from_secs(5),
        "{took:?}"
    );
    assert_gone(bg);
}

#[test]
fn sigint_while_queued_leaves_the_queue() {
    let env = Env::new();
    let blocker = env.spawn(&["run", "--slots", "1", "--", "sleep", "1"]);
    env.running(1);
    let waiter = env.spawn(&["run", "--slots", "1", "--", "true"]);
    env.queued(1);
    // SAFETY: plain kill.
    unsafe { libc::kill(waiter.id() as i32, libc::SIGTERM) };
    assert_eq!(code(&finish(waiter)), 128 + libc::SIGTERM);
    env.queued(0);
    assert_eq!(code(&finish(blocker)), 0);
}

#[test]
fn slots_cap_concurrency() {
    let env = Env::new();
    let jobs: Vec<Child> = (0..5)
        .map(|_| env.spawn(&["run", "--slots", "2", "--", "sh", "-c", LOGGED_JOB]))
        .collect();
    for j in jobs {
        let out = finish(j);
        assert_eq!(code(&out), 0, "{}", stderr(&out));
    }
    let log = env.log();
    assert_eq!(log.iter().filter(|l| *l == "start").count(), 5);
    let overlap = max_overlap(&log);
    assert!(overlap <= 2, "{overlap} jobs overlapped: {log:?}");
}

#[test]
fn queue_is_first_in_first_out() {
    let env = Env::new();
    let first = env.spawn(&[
        "run",
        "--slots",
        "1",
        "--",
        "sh",
        "-c",
        "echo 0 >> log; sleep 1.5",
    ]);
    env.running(1);
    let mut rest = Vec::new();
    for i in 1..=4 {
        let script = format!("echo {i} >> log");
        rest.push(env.spawn(&["run", "--slots", "1", "--", "sh", "-c", &script]));
        env.queued(i);
    }
    let queue = env.status()["queued"].clone();
    let positions: Vec<u64> = queue
        .as_array()
        .unwrap()
        .iter()
        .map(|q| q["position"].as_u64().unwrap())
        .collect();
    assert_eq!(positions, vec![1, 2, 3, 4]);
    assert_eq!(code(&finish(first)), 0);
    for c in rest {
        assert_eq!(code(&finish(c)), 0);
    }
    assert_eq!(env.log(), vec!["0", "1", "2", "3", "4"]);
}

#[test]
fn exclusive_never_overlaps() {
    let env = Env::new();
    let job = |name: &str| format!("echo start {name} >> log; sleep 0.4; echo end {name} >> log");
    let a = env.spawn(&["run", "--slots", "4", "--", "sh", "-c", &job("a")]);
    env.running(1);
    let x = env.spawn(&[
        "run",
        "--slots",
        "4",
        "--exclusive",
        "--",
        "sh",
        "-c",
        &job("x"),
    ]);
    env.queued(1);
    let b = env.spawn(&["run", "--slots", "4", "--", "sh", "-c", &job("b")]);
    let c = env.spawn(&["run", "--slots", "4", "--", "sh", "-c", &job("c")]);
    env.queued(3);
    for child in [a, x, b, c] {
        assert_eq!(code(&finish(child)), 0);
    }
    let log = env.log();
    let at = |l: &str| log.iter().position(|x| x == l).unwrap();
    assert!(at("start x") == at("end a") + 1, "x waits for a: {log:?}");
    assert!(
        at("end x") + 1 == at("start b").min(at("start c")),
        "b, c wait for x: {log:?}"
    );
    assert_eq!(
        max_overlap(&log[at("end x") + 1..]),
        2,
        "b and c run together: {log:?}"
    );
}

#[test]
fn waits_for_available_memory() {
    let env = Env::new();
    env.set_available_mb(100);
    let child = env.spawn(&["run", "--start-gb", "200M", "--", "true"]);
    env.queued(1);
    std::thread::sleep(Duration::from_millis(200));
    env.queued(1);
    env.set_available_mb(300);
    let out = finish(child);
    assert_eq!(code(&out), 0);
    assert!(stderr(&out).contains("waiting:"), "{}", stderr(&out));
}

#[test]
fn reservation_holds_back_the_next_job() {
    let env = Env::new();
    env.set_available_mb(1000);
    // Job a reserves 800 MB for its first 60 s; with 1000 MB available, b
    // (needing 300 MB) must wait for a even though a slot is free.
    let a = env.spawn(&[
        "run",
        "--reserve-gb",
        "800M",
        "--",
        "sh",
        "-c",
        "echo a >> log; sleep 0.6; echo a-end >> log",
    ]);
    env.running(1);
    let b = env.spawn(&[
        "run",
        "--start-gb",
        "300M",
        "--",
        "sh",
        "-c",
        "echo b >> log",
    ]);
    assert_eq!(code(&finish(a)), 0);
    assert_eq!(code(&finish(b)), 0);
    assert_eq!(env.log(), vec!["a", "a-end", "b"]);
}

#[test]
fn machine_pressure_kills_the_newest_job_first() {
    let env = Env::new();
    let opts = ["run", "--floor-gb", "500M", "--slots", "3"];
    let settle = ("MEMGATE_SETTLE_MS", "5000");
    let old = env
        .memgate()
        .env(settle.0, settle.1)
        .args(opts)
        .args(["--", "sh", "-c", "sleep 2; echo old-done >> log"])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    env.running(1);
    let new = env
        .memgate()
        .env(settle.0, settle.1)
        .args(opts)
        .args(["--", "sleep", "30"])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    env.running(2);
    env.set_available_mb(100);
    let out = finish(new);
    env.set_available_mb(32_768);
    assert_eq!(code(&out), 137);
    assert!(stderr(&out).contains("under the floor"), "{}", stderr(&out));
    let out = finish(old);
    assert_eq!(code(&out), 0, "the oldest job survives: {}", stderr(&out));
    assert_eq!(env.log(), vec!["old-done"]);
}

#[test]
fn retry_requeues_after_a_pressure_kill() {
    let env = Env::new();
    let settle = ("MEMGATE_SETTLE_MS", "5000");
    let old = env
        .memgate()
        .env(settle.0, settle.1)
        .args(["run", "--floor-gb", "500M", "--", "sleep", "2"])
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    env.running(1);
    let new = env
        .memgate()
        .env(settle.0, settle.1)
        .args([
            "run",
            "--floor-gb",
            "500M",
            "--retry",
            "1",
            "--",
            "sh",
            "-c",
            "echo try >> log; sleep 1",
        ])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    env.running(2);
    env.set_available_mb(100);
    // Killed and back in the queue (it can't start again under the floor).
    env.queued(1);
    env.set_available_mb(32_768);
    let out = finish(new);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert!(stderr(&out).contains("re-queued"), "{}", stderr(&out));
    assert_eq!(env.log(), vec!["try", "try"]);
    assert_eq!(code(&finish(old)), 0);
}

#[test]
fn batch_parallel_and_sequential() {
    let env = Env::new();
    let list = format!("# four jobs\n{LOGGED_JOB}\n{LOGGED_JOB}\n\n{LOGGED_JOB}\n{LOGGED_JOB}\n");
    fs::write(env.path("jobs.txt"), &list).unwrap();
    let out = env.run(&["batch", "--slots", "8", "-j", "2", "jobs.txt"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert!(
        stderr(&out).contains("4 ok, 0 failed, 0 not run"),
        "{}",
        stderr(&out)
    );
    let log = env.log();
    assert_eq!(log.len(), 8);
    assert_eq!(max_overlap(&log), 2, "{log:?}");

    fs::remove_file(env.path("log")).unwrap();
    let out = env.run(&["batch", "--slots", "8", "--seq", "jobs.txt"]);
    assert_eq!(code(&out), 0);
    assert_eq!(max_overlap(&env.log()), 1);
}

#[test]
fn batch_slots_are_shared_with_other_jobs() {
    let env = Env::new();
    fs::write(
        env.path("jobs.txt"),
        format!("{LOGGED_JOB}\n{LOGGED_JOB}\n{LOGGED_JOB}\n"),
    )
    .unwrap();
    let other = env.spawn(&["run", "--slots", "2", "--", "sh", "-c", LOGGED_JOB]);
    env.running(1);
    let out = env.run(&["batch", "--slots", "2", "-j", "3", "jobs.txt"]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert_eq!(code(&finish(other)), 0);
    assert!(max_overlap(&env.log()) <= 2, "{:?}", env.log());
}

#[test]
fn batch_fails_fast_unless_keep_going() {
    let env = Env::new();
    fs::write(
        env.path("jobs.txt"),
        "echo a >> log\nexit 3\necho c >> log\n",
    )
    .unwrap();
    let out = env.run(&["batch", "--seq", "jobs.txt"]);
    assert_eq!(code(&out), 1);
    let err = stderr(&out);
    assert!(err.contains("1 ok, 1 failed, 1 not run"), "{err}");
    assert!(err.contains("exit 3"), "{err}");
    assert_eq!(env.log(), vec!["a"]);

    fs::remove_file(env.path("log")).unwrap();
    let out = env.run(&["batch", "--seq", "--keep-going", "jobs.txt"]);
    assert_eq!(code(&out), 1);
    assert!(
        stderr(&out).contains("2 ok, 1 failed, 0 not run"),
        "{}",
        stderr(&out)
    );
    assert_eq!(env.log(), vec!["a", "c"]);
}

#[test]
fn batch_reads_stdin() {
    let env = Env::new();
    let mut child = env
        .memgate()
        .args(["batch", "-"])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"echo one >> log\necho two >> log\n")
        .unwrap();
    let out = finish(child);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let mut log = env.log();
    log.sort();
    assert_eq!(log, vec!["one", "two"]);
}

#[test]
fn status_json_shape() {
    let env = Env::new();
    let v = env.status();
    assert_eq!(v["available_bytes"], 32_768u64 << 20);
    assert_eq!(v["total_bytes"], 65_536u64 << 20);
    assert!(v["settings"]["slots"].as_u64().unwrap() >= 1);
    assert_eq!(v["running"], Value::Array(vec![]));
    assert_eq!(v["queued"], Value::Array(vec![]));

    let job = env.spawn(&["run", "--slots", "1", "--", &alloc(), "8", "1.5"]);
    env.running(1);
    let waiter = env.spawn(&["run", "--slots", "1", "--exclusive", "--", "true"]);
    let v = env.queued(1);
    let r = &v["running"][0];
    for key in [
        "id",
        "pid",
        "child_pid",
        "command",
        "cwd",
        "started_ms",
        "rss_bytes",
        "peak_bytes",
        "reserve_bytes",
    ] {
        assert!(r.get(key).is_some(), "running entry lacks {key}: {r}");
    }
    assert!(r["command"].as_str().unwrap().ends_with("alloc 8 1.5"));
    assert_eq!(r["state"], "running");
    let q = &v["queued"][0];
    assert_eq!(q["position"], 1);
    assert_eq!(q["exclusive"], true);
    assert_eq!(q["command"], "true");
    let rss = env.wait_status("rss", |v| {
        v["running"][0]["rss_bytes"].as_u64().unwrap_or(0) > 4 << 20
    });
    assert!(rss["running"][0]["rss_bytes"].as_u64().unwrap() < 64 << 20);

    let text = env.run(&["status"]);
    let text = String::from_utf8_lossy(&text.stdout).into_owned();
    assert!(
        text.contains("Running\n") && text.contains("Waiting: the next job runs alone"),
        "{text}"
    );
    assert!(!text.contains('\x1b'), "no colors in a pipe: {text}");
    assert_eq!(code(&finish(job)), 0);
    assert_eq!(code(&finish(waiter)), 0);
}

#[test]
fn stale_entry_of_a_killed_memgate_is_reclaimed() {
    let env = Env::new();
    let mut gate = env.spawn(&[
        "run",
        "--slots",
        "1",
        "--",
        "sh",
        "-c",
        "sleep 300 & echo $! > bg.pid; wait",
    ]);
    let bg = read_pid(&env.path("bg.pid"));
    env.running(1);
    gate.kill().unwrap(); // SIGKILL: memgate gets no chance to clean up
    gate.wait().unwrap();
    // The next memgate to open the ledger drops the entry and kills the leftovers.
    env.running(0);
    assert_gone(bg);
    let t0 = Instant::now();
    assert_eq!(code(&env.run(&["run", "--slots", "1", "--", "true"])), 0);
    assert!(
        t0.elapsed() < Duration::from_secs(5),
        "the slot was free again"
    );
}

#[test]
fn nested_memgate_does_not_take_a_second_slot() {
    let env = Env::new();
    let inner = format!(
        "{} run --slots 1 -- sh -c 'exit 5'",
        env!("CARGO_BIN_EXE_memgate")
    );
    let out = env.run(&["run", "--slots", "1", "--", "sh", "-c", &inner]);
    assert_eq!(code(&out), 5, "{}", stderr(&out));
}

#[test]
fn config_file_and_env_precedence() {
    let env = Env::new();
    let cfg = env.path("config.toml");
    fs::write(
        &cfg,
        "slots = 3\nmax_gb = \"20M\"\n[profile.big]\nmax_gb = 1\nslots = 4\n",
    )
    .unwrap();
    let memgate = || {
        let mut c = env.memgate();
        c.env("MEMGATE_CONFIG", &cfg);
        c
    };
    let json =
        |c: &mut Command| -> Value { serde_json::from_slice(&c.output().unwrap().stdout).unwrap() };
    assert_eq!(
        json(memgate().args(["status", "--json"]))["settings"]["slots"],
        3
    );
    assert_eq!(
        json(
            memgate()
                .env("MEMGATE_SLOTS", "5")
                .args(["status", "--json"])
        )["settings"]["slots"],
        5,
        "env beats the file"
    );

    // The file's 20 MB cap applies; the profile or a flag raises it.
    let out = memgate()
        .args(["run", "--", &alloc(), "64", "30"])
        .output()
        .unwrap();
    assert_eq!(code(&out), 137);
    let out = memgate()
        .args(["run", "--profile", "big", "--", &alloc(), "40", "0"])
        .output()
        .unwrap();
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let out = memgate()
        .env("MEMGATE_PROFILE", "big")
        .args(["run", "--", &alloc(), "40", "0"])
        .output()
        .unwrap();
    assert_eq!(
        code(&out),
        0,
        "MEMGATE_PROFILE selects it too: {}",
        stderr(&out)
    );
    let out = memgate()
        .args(["run", "--max-gb", "1G", "--", &alloc(), "40", "0"])
        .output()
        .unwrap();
    assert_eq!(code(&out), 0, "{}", stderr(&out));

    let out = memgate()
        .args(["run", "--profile", "nope", "--", "true"])
        .output()
        .unwrap();
    assert_eq!(code(&out), 2);
    assert!(
        stderr(&out).contains("unknown profile `nope` (defined: big)"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn config_show_reports_sources() {
    let env = Env::new();
    let cfg = env.path("config.toml");
    fs::write(&cfg, "slots = 3\njobs = 4\n[profile.release]\njobs = 2\n").unwrap();
    let out = env
        .memgate()
        .env("MEMGATE_CONFIG", &cfg)
        .env("MEMGATE_FLOOR_GB", "2")
        .args([
            "config",
            "show",
            "--json",
            "--profile",
            "release",
            "--max-gb",
            "11",
        ])
        .output()
        .unwrap();
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let src = |k: &str| v["settings"][k]["source"].as_str().unwrap().to_string();
    assert_eq!(src("max_gb"), "flag");
    assert_eq!(src("floor_gb"), "env MEMGATE_FLOOR_GB");
    assert_eq!(src("jobs"), "profile release");
    assert_eq!(src("slots"), "file");
    assert_eq!(src("test_threads"), "default");
    assert_eq!(v["settings"]["max_gb"]["value"], "11.00 GB");
    assert_eq!(v["profile"], "release");
    assert_eq!(v["config_file_exists"], true);

    let out = env
        .memgate()
        .env("MEMGATE_CONFIG", &cfg)
        .args(["config", "show"])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        text.lines()
            .any(|l| l.starts_with("slots") && l.ends_with("file")),
        "{text}"
    );
}

#[test]
fn config_init_does_not_overwrite() {
    let env = Env::new();
    let cfg = env.path("conf/memgate.toml");
    let init = |force: bool| {
        let mut c = env.memgate();
        c.env("MEMGATE_CONFIG", &cfg).args(["config", "init"]);
        if force {
            c.arg("--force");
        }
        c.output().unwrap()
    };
    let out = init(false);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        cfg.display().to_string()
    );
    let written = fs::read_to_string(&cfg).unwrap();
    assert!(
        written.contains("# max_gb = 32"),
        "64 GB fake RAM gives a 32 GB heavy cap:\n{written}"
    );
    assert!(written.contains("[profile.release]"));

    fs::write(&cfg, "slots = 1\n").unwrap();
    let out = init(false);
    assert_eq!(code(&out), 1);
    assert!(
        stderr(&out).contains("already exists; use --force"),
        "{}",
        stderr(&out)
    );
    assert_eq!(
        fs::read_to_string(&cfg).unwrap(),
        "slots = 1\n",
        "untouched"
    );
    assert_eq!(code(&init(true)), 0);
    assert_eq!(fs::read_to_string(&cfg).unwrap(), written);

    let out = env
        .memgate()
        .env("MEMGATE_CONFIG", &cfg)
        .args(["config", "check"])
        .output()
        .unwrap();
    assert_eq!(
        code(&out),
        0,
        "the generated file is valid: {}",
        stderr(&out)
    );
    let out = env
        .memgate()
        .env("MEMGATE_CONFIG", &cfg)
        .args(["config", "path"])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        cfg.display().to_string()
    );
}

#[test]
fn config_check_names_unknown_keys() {
    let env = Env::new();
    let bad = env.path("bad.toml");
    fs::write(&bad, "slots = 2\n[profile.release]\nmax_gbs = 12\n").unwrap();
    let out = env.run(&["config", "check", bad.to_str().unwrap()]);
    assert_eq!(code(&out), 2);
    let err = stderr(&out);
    assert!(
        err.contains("unknown key `max_gbs` in [profile.release]"),
        "{err}"
    );
    assert_eq!(err.trim().lines().count(), 1, "one line: {err}");

    fs::write(&bad, "slots = 0\n").unwrap();
    let out = env.run(&["config", "check", bad.to_str().unwrap()]);
    assert_eq!(code(&out), 2);
    assert!(stderr(&out).contains("`slots`"), "{}", stderr(&out));

    // A broken config file stops jobs with the same error and a hint, not a panic.
    fs::write(&bad, "slotz = 2\n").unwrap();
    let out = env
        .memgate()
        .env("MEMGATE_CONFIG", &bad)
        .args(["run", "--", "true"])
        .output()
        .unwrap();
    assert_eq!(code(&out), 2);
    let err = stderr(&out);
    assert!(
        err.starts_with("memgate: ") && err.contains("unknown key `slotz`"),
        "{err}"
    );
    assert!(err.contains("the command was not run"), "{err}");
    assert_eq!(err.trim().lines().count(), 3, "{err}");

    let good = env.path("good.toml");
    fs::write(
        &good,
        "slots = 2\nmax_gb = \"12G\"\nenv = false\n[profile.release]\njobs = 2\n",
    )
    .unwrap();
    let out = env.run(&["config", "check", good.to_str().unwrap()]);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert!(String::from_utf8_lossy(&out.stdout).contains("ok (3 setting(s), 1 profile(s))"));
}

#[test]
fn completions_for_each_shell() {
    let env = Env::new();
    for shell in ["bash", "zsh", "fish"] {
        let out = env.run(&["completions", shell]);
        assert_eq!(code(&out), 0);
        let script = String::from_utf8_lossy(&out.stdout);
        assert!(
            script.contains("memgate") && script.contains("max-gb"),
            "{shell}"
        );
    }
    assert_eq!(code(&env.run(&["completions", "tcsh"])), 2);
}

#[test]
fn version_and_help() {
    let env = Env::new();
    let out = env.run(&["--version"]);
    assert_eq!(code(&out), 0);
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        format!("memgate {}", env!("CARGO_PKG_VERSION"))
    );
    let out = env.run(&["--help"]);
    assert!(String::from_utf8_lossy(&out.stdout).contains("Exit codes:"));
    let out = env.run(&["run", "--max-gb", "lots", "--", "true"]);
    assert_eq!(code(&out), 2);
    assert!(
        stderr(&out).contains("`lots` is not a size"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn legacy_invocation_works_unchanged() {
    // How the earlier wrapper script was called: its flags, `--`, the command,
    // and its environment variable names.
    let env = Env::new();
    let out = env
        .memgate()
        .env("CARGO_BUILD_JOBS", "2")
        .env("MEMGATE_JOBS", "6")
        .args([
            "run", "--max-gb", "9", "--floor-gb", "0.001", "--start-gb", "0", "--", "sh", "-c",
            "echo $CARGO_BUILD_JOBS $RUST_TEST_THREADS $NEXTEST_TEST_THREADS $CARGO_INCREMENTAL; exit 3",
        ])
        .output()
        .unwrap();
    assert_eq!(code(&out), 3, "{}", stderr(&out));
    let threads = String::from_utf8_lossy(&out.stdout).trim().to_string();
    assert!(
        threads.starts_with("2 "),
        "an exported CARGO_BUILD_JOBS beats the default and MEMGATE_JOBS: {threads}"
    );
    let err = stderr(&out);
    let last = err.trim().lines().last().unwrap_or_default();
    assert!(
        last.starts_with("memgate: peak ") && last.contains("exit 3"),
        "{err}"
    );

    let out = env
        .memgate()
        .env("MEMGUARD_MAX_GB", "0.02")
        .args(["run", "--", &alloc(), "64", "30"])
        .output()
        .unwrap();
    assert_eq!(code(&out), 137);
    assert!(
        stderr(&out).contains("over the cap of 20 MB"),
        "{}",
        stderr(&out)
    );

    let v: Value = serde_json::from_slice(
        &env.memgate()
            .env("MEMGUARD_SLOTS", "1")
            .args(["status", "--json"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    assert_eq!(v["settings"]["slots"], 1);
    let out = env
        .memgate()
        .env("MEMGUARD_SLOTS", "1")
        .env("MEMGATE_SLOTS", "4")
        .args(["config", "show", "--json"])
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["settings"]["slots"]["source"], "env MEMGATE_SLOTS");
}

#[test]
fn explicit_flags_beat_exported_cargo_variables() {
    let env = Env::new();
    let script = "echo $CARGO_BUILD_JOBS $RUST_TEST_THREADS $NEXTEST_TEST_THREADS";
    let cfg = env.path("config.toml");
    fs::write(&cfg, "jobs = 5\ntest_threads = 5\n").unwrap();
    let run = |args: &[&str]| {
        let out = env
            .memgate()
            .env("MEMGATE_CONFIG", &cfg)
            .env("CARGO_BUILD_JOBS", "2")
            .env("RUST_TEST_THREADS", "3")
            .args(["run"])
            .args(args)
            .args(["--", "sh", "-c", script])
            .output()
            .unwrap();
        assert_eq!(code(&out), 0, "{}", stderr(&out));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    // Flags win over inherited values.
    assert_eq!(run(&["--jobs", "6", "--test-threads", "4"]), "6 4 4");
    // Config values only fill what is unset.
    assert_eq!(run(&[]), "2 3 5");
}

#[test]
fn warns_when_callers_disagree_on_slots() {
    let env = Env::new();
    let blocker = env.spawn(&["run", "--slots", "2", "--", "sleep", "1"]);
    env.running(1);
    let out = env.run(&["run", "--slots", "3", "--", "true"]);
    assert_eq!(code(&out), 0);
    let err = stderr(&out);
    assert!(
        err.contains("uses slots = 3, but other jobs in the ledger use 2"),
        "{err}"
    );
    let out = env.run(&["run", "--slots", "2", "--", "true"]);
    assert!(
        !stderr(&out).contains("other jobs in the ledger"),
        "{}",
        stderr(&out)
    );
    assert_eq!(code(&finish(blocker)), 0);
}

const LEAK: &str = "(IOGPUFamily) IOReturn IOGPUDevice::new_resource(...): PID {PID} may be leaking IOGPUResource (count={COUNT})";

fn leak_line(pid: i32, count: u64) -> String {
    LEAK.replace("{PID}", &pid.to_string())
        .replace("{COUNT}", &count.to_string())
}

const LEAKY_JOB: &str = "echo $$ > job.pid; sleep 300 & echo $! > bg.pid; wait";

#[test]
fn kernel_gpu_leak_report_in_the_jobs_tree_kills_it_with_exit_137() {
    let env = Env::new();
    let t0 = Instant::now();
    let child = env.spawn_cmd(env.hang_memgate(), &["run", "--", "sh", "-c", LEAKY_JOB]);
    let leaker = read_pid(&env.path("bg.pid"));
    env.running(1);
    // The kernel names a grandchild of the job, not the job's leader.
    env.klog_append(&leak_line(leaker, 400_000));
    let out = finish(child);
    assert_eq!(code(&out), 137, "{}", stderr(&out));
    let err = stderr(&out);
    assert!(
        err.contains("GPU resource leak reported by the kernel, count=400000"),
        "{err}"
    );
    assert!(t0.elapsed() < Duration::from_secs(10));
    assert_gone(leaker);
    assert_gone(read_pid(&env.path("job.pid")));
    env.running(0);
}

#[test]
fn kernel_gpu_leak_report_for_another_process_does_not_kill_the_job() {
    let env = Env::new();
    let child = env.spawn_cmd(
        env.hang_memgate(),
        &["run", "--", "sh", "-c", "echo $$ > job.pid; sleep 2"],
    );
    let job = read_pid(&env.path("job.pid"));
    env.running(1);
    // Not in the tree: this test process, init, and a pid that does not exist.
    env.klog_append(&leak_line(std::process::id() as i32, 2_900_000));
    env.klog_append(&leak_line(1, 2_900_000));
    env.klog_append(&leak_line(4_000_000, 2_900_000));
    // In the tree but under the default threshold of 400000.
    env.klog_append(&leak_line(job, 399_999));
    let out = finish(child);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert!(!stderr(&out).contains("leak"), "{}", stderr(&out));
}

#[test]
fn gpu_leak_threshold_and_the_gate_switch_are_configurable() {
    let env = Env::new();
    // A lower threshold makes a small report fatal.
    let child = env.spawn_cmd(
        env.hang_memgate(),
        &[
            "run",
            "--gpu-leak-count",
            "1000",
            "--",
            "sh",
            "-c",
            LEAKY_JOB,
        ],
    );
    let leaker = read_pid(&env.path("bg.pid"));
    env.running(1);
    env.klog_append(&leak_line(leaker, 1000));
    let out = finish(child);
    assert_eq!(code(&out), 137, "{}", stderr(&out));
    assert!(stderr(&out).contains("count=1000"), "{}", stderr(&out));
    assert_gone(leaker);

    // --no-hang-gate: the same report is ignored.
    let _ = fs::remove_file(env.path("bg.pid"));
    let child = env.spawn_cmd(
        env.hang_memgate(),
        &[
            "run",
            "--no-hang-gate",
            "--",
            "sh",
            "-c",
            "echo $$ > job.pid; sleep 2",
        ],
    );
    let job = read_pid(&env.path("job.pid"));
    env.running(1);
    env.klog_append(&leak_line(job, 2_900_000));
    let out = finish(child);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
}

#[test]
fn system_stall_kills_a_gpu_job_at_once_but_a_cpu_job_only_on_the_second_stall() {
    let env = Env::new();
    // The monitor thread is held up for 1.8 s, as a starved one would be.
    let stalled = |env: &Env| {
        let mut c = env.hang_memgate();
        c.env("MEMGATE_TEST_STALL_MS", "1800");
        c
    };
    let t0 = Instant::now();
    let child = env.spawn_cmd(
        stalled(&env),
        &["run", "--gpu", "--stall-secs", "1", "--", "sleep", "30"],
    );
    let out = finish(child);
    assert_eq!(code(&out), 137, "{}", stderr(&out));
    assert!(stderr(&out).contains("system stall"), "{}", stderr(&out));
    assert!(t0.elapsed() < Duration::from_secs(15));

    // A job that is not a GPU job survives the first stall.
    let child = env.spawn_cmd(
        stalled(&env),
        &["run", "--stall-secs", "1", "--", "sleep", "4"],
    );
    let out = finish(child);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert!(
        stderr(&out).contains("unresponsive for"),
        "near miss is logged: {}",
        stderr(&out)
    );

    // A stall under the limit is no stall at all.
    let child = env.spawn_cmd(
        stalled(&env),
        &["run", "--gpu", "--stall-secs", "5", "--", "sleep", "4"],
    );
    assert_eq!(code(&finish(child)), 0);
}

#[test]
fn gpu_job_whose_memory_grows_too_fast_is_killed_but_a_cpu_job_is_not() {
    let env = Env::new();
    let args = [
        "run",
        "--gpu",
        "--gpu-growth-gb",
        "20M",
        "--gpu-growth-secs",
        "10",
        "--",
        &alloc(),
        "64",
        "30",
    ];
    let out = finish(env.spawn_cmd(env.hang_memgate(), &args));
    assert_eq!(code(&out), 137, "{}", stderr(&out));
    assert!(
        stderr(&out).contains("GPU memory runaway"),
        "{}",
        stderr(&out)
    );

    let out = finish(env.spawn_cmd(
        env.hang_memgate(),
        &["run", "--gpu-growth-gb", "20M", "--", &alloc(), "64", "1"],
    ));
    assert_eq!(
        code(&out),
        0,
        "only --gpu jobs are guarded for growth: {}",
        stderr(&out)
    );
    let out = finish(env.spawn_cmd(
        env.hang_memgate(),
        &[
            "run",
            "--gpu",
            "--gpu-growth-gb",
            "0",
            "--",
            &alloc(),
            "64",
            "1",
        ],
    ));
    assert_eq!(code(&out), 0, "0 turns the guard off: {}", stderr(&out));
}

#[test]
fn stopping_and_continuing_memgate_is_not_a_system_stall() {
    // Ctrl-Z then fg: memgate is stopped for seconds while the machine is fine.
    let env = Env::new();
    let child = env.spawn_cmd(
        env.hang_memgate(),
        &["run", "--gpu", "--stall-secs", "1", "--", "sleep", "6"],
    );
    env.running(1);
    std::thread::sleep(Duration::from_millis(800));
    let pid = child.id() as i32;
    // SAFETY: signals to the memgate process this test started.
    unsafe { libc::kill(pid, libc::SIGSTOP) };
    std::thread::sleep(Duration::from_millis(2500));
    unsafe { libc::kill(pid, libc::SIGCONT) };
    let out = finish(child);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert!(!stderr(&out).contains("stall"), "{}", stderr(&out));
}

#[test]
fn status_is_live_in_a_terminal_and_shows_logs() {
    use std::io::Read;
    use std::os::fd::FromRawFd;
    use std::os::unix::process::CommandExt;
    use std::sync::{Arc, Mutex};

    let env = Env::new();
    let log = fs::File::create(env.path("job.log")).unwrap();
    let script = "echo first-line; while [ ! -e stop ]; do sleep 0.05; done; echo last-line";
    let job = env
        .memgate()
        .args(["run", "--", "sh", "-c", script])
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .spawn()
        .unwrap();
    env.running(1);

    let (mut master, mut slave) = (0, 0);
    let mut size = libc::winsize {
        ws_row: 24,
        ws_col: 100,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: openpty fills in two descriptors that the Files below then own.
    let (mut master, slave) = unsafe {
        let none = std::ptr::null_mut();
        let r = libc::openpty(
            &mut master,
            &mut slave,
            none,
            none.cast(),
            std::ptr::from_mut(&mut size),
        );
        assert_eq!(r, 0, "{}", std::io::Error::last_os_error());
        libc::fcntl(master, libc::F_SETFD, libc::FD_CLOEXEC);
        (fs::File::from_raw_fd(master), fs::File::from_raw_fd(slave))
    };
    let mut cmd = env.memgate();
    cmd.args(["status", "-i", "0.1"])
        .env("TERM", "xterm")
        .env("NO_COLOR", "1")
        .stdin(slave.try_clone().unwrap())
        .stdout(slave.try_clone().unwrap())
        .stderr(slave);
    // SAFETY: setsid and ioctl are async-signal-safe.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            if libc::ioctl(0, libc::TIOCSCTTY as _, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut live = cmd.spawn().unwrap();
    drop(cmd); // closes our copies of the slave side

    let screen = Arc::new(Mutex::new(Vec::new()));
    let reader = {
        let (mut from, screen) = (master.try_clone().unwrap(), screen.clone());
        std::thread::spawn(move || {
            let mut buf = [0; 4096];
            while let Ok(n @ 1..) = from.read(&mut buf) {
                screen.lock().unwrap().extend_from_slice(&buf[..n]);
            }
        })
    };
    let wait_for = |what: &str| {
        let t0 = Instant::now();
        loop {
            let text = String::from_utf8_lossy(&screen.lock().unwrap()).into_owned();
            if text.contains(what) {
                return;
            }
            assert!(t0.elapsed() < TIMEOUT, "no {what:?} on screen: {text:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    wait_for("Slots   1 of ");
    master.write_all(b"\r").unwrap();
    wait_for("\nfirst-line");
    fs::write(env.path("stop"), "").unwrap();
    wait_for("\nlast-line");
    wait_for("ended, peak");
    master.write_all(b"\x1b").unwrap();
    wait_for("No jobs running or waiting.");
    master.write_all(b"q").unwrap();
    wait_for("\x1b[?1049l");
    assert_eq!(live.wait().unwrap().code(), Some(0));
    drop(master);
    reader.join().unwrap();
    assert_eq!(code(&finish(job)), 0);
}

#[test]
fn light_jobs_do_not_wait_for_heavy_ones() {
    let env = Env::new();
    let wait = "while [ ! -e stop ]; do sleep 0.05; done";
    let heavy = ["run", "--slots", "3", "--heavy", "--", "sh", "-c", wait];
    let first = env.spawn(&heavy);
    let v = env.running(1);
    assert_eq!(v["running"][0]["class"], "heavy");
    let second = env.spawn(&heavy);
    env.queued(1);

    let out = env.run(&["run", "--slots", "3", "--", "sh", "-c", "exit 4"]);
    assert_eq!(code(&out), 4);
    assert!(!stderr(&out).contains("waiting"), "{}", stderr(&out));

    let text = env.run(&["status"]);
    let text = String::from_utf8_lossy(&text.stdout).into_owned();
    assert!(
        text.contains("the next heavy job needs a heavy slot"),
        "{text}"
    );
    fs::write(env.path("stop"), "").unwrap();
    assert_eq!(code(&finish(first)), 0);
    let out = finish(second);
    assert_eq!(code(&out), 0);
    let err = stderr(&out);
    assert!(err.contains("1 of 1 heavy slots busy"), "{err}");
    assert!(err.contains("a heavy job because of --heavy"), "{err}");
    assert!(err.contains("start by itself"), "{err}");
}

#[test]
fn a_mistyped_command_fails_without_queueing() {
    let env = Env::new();
    let blocker = env.spawn(&["run", "--slots", "1", "--", "sleep", "3"]);
    env.running(1);
    let t0 = Instant::now();
    let out = env.run(&["run", "--slots", "1", "--", "statsu"]);
    assert_eq!(code(&out), 127);
    assert!(t0.elapsed() < Duration::from_secs(2), "it did not wait");
    assert!(
        stderr(&out).contains("memgate's own commands"),
        "{}",
        stderr(&out)
    );
    assert_eq!(code(&finish(blocker)), 0);
}

#[test]
fn guide_follows_the_settings() {
    let env = Env::new();
    let cfg = env.path("config.toml");
    fs::write(&cfg, "slots = 5\nheavy_slots = 2\nlight_max_gb = 3\n").unwrap();
    let out = env
        .memgate()
        .env("MEMGATE_CONFIG", &cfg)
        .arg("guide")
        .output()
        .unwrap();
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("At most 5 jobs run at once, 2 of them heavy"),
        "{text}"
    );
    assert!(text.contains("up to 3 GB each"), "{text}");
}
