//! macOS: sysctl and libproc. Per-process memory is the physical footprint
//! (`proc_pid_rusage`), at least the resident size.

use std::ffi::{CStr, CString, OsStr};
use std::mem::{size_of, zeroed};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;

use libc::c_int;

use super::Proc;

/// `SZOMB` from `<sys/proc.h>`.
const SZOMB: u32 = 5;

/// Reads an integer sysctl of 4 or 8 bytes.
fn sysctl_uint(name: &str) -> Option<u64> {
    let name = CString::new(name).ok()?;
    let mut buf = [0u8; 8];
    let mut len = buf.len();
    // SAFETY: buf is valid for len bytes; the kernel writes at most len bytes and updates len.
    let r = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if r != 0 {
        return None;
    }
    match len {
        4 => Some(u64::from(u32::from_ne_bytes(buf[..4].try_into().ok()?))),
        8 => Some(u64::from_ne_bytes(buf)),
        _ => None,
    }
}

pub fn total_memory() -> u64 {
    sysctl_uint("hw.memsize").unwrap_or(0)
}

pub fn available_memory() -> u64 {
    let total = total_memory();
    // The kernel's own estimate of free memory as a percentage, counting
    // reclaimable caches; the same number `memory_pressure` prints.
    if let Some(level) = sysctl_uint("kern.memorystatus_level").filter(|l| *l <= 100) {
        return total / 100 * level;
    }
    let free = sysctl_uint("vm.page_free_count").unwrap_or(0);
    free * sysctl_uint("hw.pagesize").unwrap_or(4096)
}

fn bsd_info(pid: i32) -> Option<libc::proc_bsdinfo> {
    // SAFETY: proc_bsdinfo is plain data; proc_pidinfo writes at most `size` bytes into it.
    unsafe {
        let mut info: libc::proc_bsdinfo = zeroed();
        let size = size_of::<libc::proc_bsdinfo>() as c_int;
        let n = libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size,
        );
        (n == size).then_some(info)
    }
}

fn resident(pid: i32) -> u64 {
    // SAFETY: as in bsd_info.
    unsafe {
        let mut info: libc::proc_taskinfo = zeroed();
        let size = size_of::<libc::proc_taskinfo>() as c_int;
        let n = libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTASKINFO,
            0,
            (&mut info as *mut libc::proc_taskinfo).cast(),
            size,
        );
        if n == size {
            info.pti_resident_size
        } else {
            0
        }
    }
}

/// The process's physical footprint (`ri_phys_footprint`, what Activity
/// Monitor shows as "Memory"), which includes GPU allocations. `None` for
/// processes we may not inspect.
fn footprint(pid: i32) -> Option<u64> {
    // SAFETY: rusage_info_v2 is plain data; proc_pid_rusage fills it for
    // flavor RUSAGE_INFO_V2 and returns 0 on success.
    unsafe {
        let mut info: libc::rusage_info_v2 = zeroed();
        let r = libc::proc_pid_rusage(
            pid,
            libc::RUSAGE_INFO_V2,
            (&mut info as *mut libc::rusage_info_v2).cast(),
        );
        (r == 0).then_some(info.ri_phys_footprint)
    }
}

fn start_of(info: &libc::proc_bsdinfo) -> u64 {
    info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec
}

pub fn processes() -> Vec<Proc> {
    // SAFETY: a null buffer asks for the pid count; the second call writes at
    // most the given number of bytes into `pids`.
    let pids = unsafe {
        let n = libc::proc_listallpids(std::ptr::null_mut(), 0);
        if n <= 0 {
            return Vec::new();
        }
        let mut pids = vec![0 as c_int; n as usize + 64];
        let bytes = (pids.len() * size_of::<c_int>()) as c_int;
        let n = libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes);
        if n <= 0 {
            return Vec::new();
        }
        pids.truncate(n as usize);
        pids
    };
    pids.into_iter()
        .filter(|&pid| pid > 0)
        .filter_map(|pid| {
            let info = bsd_info(pid)?;
            Some(Proc {
                pid,
                ppid: info.pbi_ppid as i32,
                pgid: info.pbi_pgid as i32,
                rss: super::memory_reading(resident(pid), footprint(pid)),
                start: start_of(&info),
            })
        })
        .collect()
}

pub fn proc_start(pid: i32) -> Option<u64> {
    let info = bsd_info(pid)?;
    (info.pbi_status != SZOMB).then(|| start_of(&info))
}

/// `struct vnode_fdinfowithpath` from `<sys/proc_info.h>`, which libc lacks.
#[repr(C)]
struct FdPath {
    openflags: u32,
    status: u32,
    offset: i64,
    kind: i32,
    guardflags: u32,
    vnode: libc::vnode_info_path,
}

/// `PROC_PIDFDVNODEPATHINFO` from `<sys/proc_info.h>`.
const PIDFD_VNODE_PATH: c_int = 2;

/// The path of the file open as `fd` in process `pid`; `None` for pipes and sockets.
pub fn fd_path(pid: i32, fd: i32) -> Option<PathBuf> {
    // SAFETY: FdPath is plain data; the kernel writes at most `size` bytes
    // into it and ends the path with a NUL.
    unsafe {
        let mut info: FdPath = zeroed();
        let size = size_of::<FdPath>() as c_int;
        let n = libc::proc_pidfdinfo(
            pid,
            fd,
            PIDFD_VNODE_PATH,
            (&mut info as *mut FdPath).cast(),
            size,
        );
        if n != size {
            return None;
        }
        let path = CStr::from_ptr(info.vnode.vip_path.as_ptr().cast()).to_bytes();
        (!path.is_empty()).then(|| PathBuf::from(OsStr::from_bytes(path)))
    }
}
