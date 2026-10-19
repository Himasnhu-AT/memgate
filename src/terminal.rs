//! Terminal job control, so interactive commands behave as if the shell had
//! started them: the job's process group gets the terminal (Ctrl-C and
//! keyboard input go to it), and Ctrl-Z suspends memgate along with it.

use std::io;
use std::mem::zeroed;
use std::ptr::null_mut;

/// Whether memgate owns the terminal on stdin (runs in the foreground).
pub fn is_interactive() -> bool {
    // SAFETY: plain syscalls on fd 0.
    unsafe { libc::isatty(0) == 1 && libc::tcgetpgrp(0) == libc::getpgrp() }
}

/// Makes `pgrp` the terminal's foreground group. SIGTTOU is ignored while
/// doing so; otherwise a background caller would be stopped.
pub fn set_foreground(pgrp: libc::pid_t) {
    // SAFETY: sigaction structs are plain data; fd 0 is a terminal (checked by callers).
    unsafe {
        let mut ignore: libc::sigaction = zeroed();
        ignore.sa_sigaction = libc::SIG_IGN;
        let mut old: libc::sigaction = zeroed();
        libc::sigaction(libc::SIGTTOU, &ignore, &mut old);
        libc::tcsetpgrp(0, pgrp);
        libc::sigaction(libc::SIGTTOU, &old, null_mut());
    }
}

/// Takes the terminal back for memgate's own group.
pub fn take_back() {
    // SAFETY: getpgrp cannot fail.
    set_foreground(unsafe { libc::getpgrp() });
}

/// The job was stopped (Ctrl-Z): stop memgate too, so the shell sees a
/// stopped job, and resume the job when memgate is continued.
pub fn suspend_with(job: libc::pid_t) {
    take_back();
    // SAFETY: plain syscalls. SIGTSTP keeps its default action (stop).
    unsafe {
        libc::kill(libc::getpid(), libc::SIGTSTP);
        // Continued. Hand the terminal back only if we are in the foreground (`fg`, not `bg`).
        if libc::tcgetpgrp(0) == libc::getpgrp() {
            set_foreground(job);
        }
        libc::killpg(job, libc::SIGCONT);
    }
}

/// Runs in the child between fork and exec: a new process group, the
/// terminal if interactive, and on Linux death with the parent.
pub fn child_setup(interactive: bool) -> io::Result<()> {
    // SAFETY: only async-signal-safe calls, as required between fork and exec.
    unsafe {
        if libc::setpgid(0, 0) != 0 {
            return Err(io::Error::last_os_error());
        }
        if interactive {
            let mut set: libc::sigset_t = zeroed();
            libc::sigemptyset(&mut set);
            libc::sigaddset(&mut set, libc::SIGTTOU);
            let mut old: libc::sigset_t = zeroed();
            libc::pthread_sigmask(libc::SIG_BLOCK, &set, &mut old);
            libc::tcsetpgrp(0, libc::getpid());
            libc::pthread_sigmask(libc::SIG_SETMASK, &old, null_mut());
        }
        #[cfg(target_os = "linux")]
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong);
    }
    Ok(())
}
