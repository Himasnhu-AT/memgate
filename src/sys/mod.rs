//! Memory and process information from the operating system.
//!
//! Testing hooks (environment variables, not part of the stable interface):
//! `MEMGATE_TEST_TOTAL_MB` fakes total RAM, `MEMGATE_TEST_AVAILABLE_MB` fakes
//! available memory, and `MEMGATE_TEST_AVAILABLE_FILE` names a file holding
//! the available MB, re-read on every check so tests can simulate pressure.

use std::path::PathBuf;
use std::sync::OnceLock;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos as platform;

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
compile_error!("memgate supports macOS and Linux");

use crate::units::MIB;

/// One process. `start` is an opaque start time used to tell a process from
/// a later one that reuses its pid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Proc {
    pub pid: i32,
    pub ppid: i32,
    pub pgid: i32,
    /// Memory in use: resident size, or on macOS the larger of that and the
    /// physical footprint (see `memory_reading`).
    pub rss: u64,
    pub start: u64,
}

/// The memory figure memgate uses for a process, from its resident size and
/// (macOS) its physical footprint. The footprint also counts compressed
/// pages and IOAccelerator allocations, which is where Metal buffers live in
/// unified memory and never show in the resident size; compression can make
/// it the smaller of the two, so the larger is taken.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn memory_reading(resident: u64, footprint: Option<u64>) -> u64 {
    resident.max(footprint.unwrap_or(0))
}

fn fake_mb(var: &str) -> Option<u64> {
    let v = std::env::var(var).ok()?;
    let mb: f64 = v.trim().parse().ok()?;
    Some((mb * MIB as f64) as u64)
}

/// Physical memory in bytes.
pub fn total_memory() -> u64 {
    fake_mb("MEMGATE_TEST_TOTAL_MB").unwrap_or_else(platform::total_memory)
}

/// Memory the kernel could hand out now without swapping hard, in bytes:
/// `kern.memorystatus_level` × RAM on macOS, `MemAvailable` on Linux.
pub fn available_memory() -> u64 {
    if let Some(path) = std::env::var_os("MEMGATE_TEST_AVAILABLE_FILE") {
        if let Some(mb) = std::fs::read_to_string(path)
            .ok()
            .and_then(|s| s.trim().parse::<f64>().ok())
        {
            return (mb * MIB as f64) as u64;
        }
    }
    fake_mb("MEMGATE_TEST_AVAILABLE_MB").unwrap_or_else(platform::available_memory)
}

/// A snapshot of every process the current user can see.
pub fn processes() -> Vec<Proc> {
    platform::processes()
}

/// Where a process's stdout or stderr goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Output {
    File(PathBuf),
    Terminal,
    /// `/dev/null`.
    Discarded,
    /// A pipe or socket to another program, or a process we may not inspect.
    Other,
}

/// Where file descriptor `fd` of process `pid` goes.
pub fn output(pid: i32, fd: i32) -> Output {
    let Some(path) = platform::fd_path(pid, fd) else {
        return Output::Other;
    };
    if path.as_os_str() == "/dev/null" {
        Output::Discarded
    } else if ["/dev/tty", "/dev/pts/", "/dev/console"]
        .iter()
        .any(|t| path.to_string_lossy().starts_with(t))
    {
        Output::Terminal
    } else if path.is_file() {
        Output::File(path)
    } else {
        Output::Other
    }
}

/// The start time of a live process, or `None` if it is gone or a zombie.
pub fn proc_start(pid: i32) -> Option<u64> {
    if pid <= 0 {
        return None;
    }
    platform::proc_start(pid)
}

/// Whether `pid` is still the process that started at `start`.
pub fn is_alive(pid: i32, start: u64) -> bool {
    proc_start(pid) == Some(start)
}

/// This process's start time.
pub fn self_start() -> u64 {
    static START: OnceLock<u64> = OnceLock::new();
    *START.get_or_init(|| proc_start(std::process::id() as i32).unwrap_or(0))
}

pub fn cpus() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get())
}

/// Fields of Linux's `/proc/<pid>/stat` that memgate uses.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Stat {
    pub state: char,
    pub ppid: i32,
    pub pgid: i32,
    pub start: u64,
    pub rss_pages: u64,
}

/// Parses `/proc/<pid>/stat`. The command name may hold spaces and parens, so
/// fields are counted from the last `)`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn parse_proc_stat(s: &str) -> Option<Stat> {
    let rest = s.get(s.rfind(')')? + 1..)?;
    let f: Vec<&str> = rest.split_whitespace().collect();
    if f.len() < 22 {
        return None;
    }
    Some(Stat {
        state: f[0].chars().next()?,
        ppid: f[1].parse().ok()?,
        pgid: f[2].parse().ok()?,
        start: f[19].parse().ok()?,
        rss_pages: f[21].parse().ok()?,
    })
}

/// A `kB` value from `/proc/meminfo`, in bytes.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn parse_meminfo(s: &str, key: &str) -> Option<u64> {
    s.lines().find_map(|line| {
        let (k, v) = line.split_once(':')?;
        if k.trim() != key {
            return None;
        }
        let kb: u64 = v.split_whitespace().next()?.parse().ok()?;
        Some(kb * 1024)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_reading_takes_the_larger_of_resident_and_footprint() {
        assert_eq!(
            memory_reading(100, Some(300)),
            300,
            "GPU memory is not resident"
        );
        assert_eq!(
            memory_reading(300, Some(100)),
            300,
            "compressed pages shrink the footprint"
        );
        assert_eq!(memory_reading(100, None), 100, "no footprint available");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn footprint_of_a_child_with_touched_memory_is_plausible() {
        use std::io::{BufRead, BufReader};
        // perl allocates and touches ~200 MB, reports it, then sleeps.
        let mut child = std::process::Command::new("perl")
            .args([
                "-e",
                "$x = 'a' x 200_000_000; $| = 1; print \"ready\\n\"; sleep 30;",
            ])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let pid = child.id() as i32;
        let mine = processes().into_iter().find(|p| p.pid == pid);
        let _ = child.kill();
        let _ = child.wait();
        let rss = mine.expect("child listed").rss;
        assert!(
            (190_000_000..600_000_000).contains(&rss),
            "reading {rss} is not near the 200 MB the child touched"
        );
    }

    #[test]
    fn proc_stat_with_awkward_name() {
        let line = "4242 (my (odd) name) S 100 4242 4242 0 -1 4194560 1 0 0 0 3 1 0 0 20 0 1 0 987654 12345678 2048 18446744073709551615 1 1 0 0 0 0 0 0 0 0 0 0 17 3 0 0 0 0 0";
        let st = parse_proc_stat(line).unwrap();
        assert_eq!(
            st,
            Stat {
                state: 'S',
                ppid: 100,
                pgid: 4242,
                start: 987654,
                rss_pages: 2048
            }
        );
        assert!(parse_proc_stat("12 (short) S 1 2").is_none());
    }

    #[test]
    fn meminfo() {
        let text = "MemTotal:       16303864 kB\nMemFree:         1000000 kB\nMemAvailable:    8000000 kB\n";
        assert_eq!(parse_meminfo(text, "MemTotal"), Some(16303864 * 1024));
        assert_eq!(parse_meminfo(text, "MemAvailable"), Some(8000000 * 1024));
        assert_eq!(parse_meminfo(text, "Cached"), None);
    }

    #[test]
    fn live_system_readings() {
        assert!(platform::total_memory() > 0);
        let avail = platform::available_memory();
        assert!(avail > 0 && avail <= platform::total_memory());
        let me = std::process::id() as i32;
        let procs = processes();
        let mine = procs
            .iter()
            .find(|p| p.pid == me)
            .expect("own process listed");
        assert!(mine.rss > 0);
        assert_eq!(proc_start(me), Some(mine.start));
        assert!(is_alive(me, self_start()));
        assert!(
            !is_alive(me, self_start() + 1),
            "a different start time is a different process"
        );
    }

    #[test]
    fn output_of_a_child_is_found() {
        use std::process::{Command, Stdio};
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("a log");
        let mut child = Command::new("sleep")
            .arg("30")
            .stdout(std::fs::File::create(&log).unwrap())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        let found = (output(pid, 1), output(pid, 2));
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(found.0, Output::File(log.canonicalize().unwrap()));
        assert_eq!(found.1, Output::Discarded);
        assert_eq!(output(pid, 1), Output::Other, "the process is gone");
    }

    #[test]
    fn dead_process_is_not_alive() {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id() as i32;
        child.wait().unwrap();
        assert_eq!(proc_start(pid), None);
    }
}
