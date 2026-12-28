//! Linux: `/proc`.

use std::fs;
use std::path::PathBuf;

use super::{parse_meminfo, parse_proc_stat, Proc, Stat};

fn meminfo() -> String {
    fs::read_to_string("/proc/meminfo").unwrap_or_default()
}

pub fn total_memory() -> u64 {
    parse_meminfo(&meminfo(), "MemTotal").unwrap_or(0)
}

pub fn available_memory() -> u64 {
    let text = meminfo();
    parse_meminfo(&text, "MemAvailable").unwrap_or_else(|| {
        // Kernels before 3.14 have no MemAvailable.
        parse_meminfo(&text, "MemFree").unwrap_or(0) + parse_meminfo(&text, "Cached").unwrap_or(0)
    })
}

fn page_size() -> u64 {
    // SAFETY: sysconf has no preconditions.
    let n = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if n > 0 {
        n as u64
    } else {
        4096
    }
}

fn stat(pid: i32) -> Option<Stat> {
    parse_proc_stat(&fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}

pub fn processes() -> Vec<Proc> {
    let page = page_size();
    let Ok(dir) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    dir.filter_map(|e| {
        let pid: i32 = e.ok()?.file_name().to_str()?.parse().ok()?;
        let st = stat(pid)?;
        Some(Proc {
            pid,
            ppid: st.ppid,
            pgid: st.pgid,
            rss: st.rss_pages * page,
            start: st.start,
        })
    })
    .collect()
}

pub fn proc_start(pid: i32) -> Option<u64> {
    let st = stat(pid)?;
    (st.state != 'Z' && st.state != 'X').then_some(st.start)
}

/// The path of the file open as `fd` in process `pid`; `None` for pipes and sockets.
pub fn fd_path(pid: i32, fd: i32) -> Option<PathBuf> {
    let path = fs::read_link(format!("/proc/{pid}/fd/{fd}")).ok()?;
    path.is_absolute().then_some(path)
}
