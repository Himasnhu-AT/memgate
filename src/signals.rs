//! SIGINT, SIGTERM and SIGHUP are recorded, not acted on; the job loops
//! forward them to their process trees.

use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};

static COUNT: AtomicUsize = AtomicUsize::new(0);
static LAST: AtomicI32 = AtomicI32::new(0);
static RESUMES: AtomicUsize = AtomicUsize::new(0);

extern "C" fn record(sig: libc::c_int) {
    LAST.store(sig, Ordering::SeqCst);
    COUNT.fetch_add(1, Ordering::SeqCst);
}

extern "C" fn resumed(_: libc::c_int) {
    RESUMES.fetch_add(1, Ordering::SeqCst);
}

/// How many times memgate was continued after being stopped (Ctrl-Z, `fg`).
pub fn resumes() -> usize {
    RESUMES.load(Ordering::SeqCst)
}

pub fn install() {
    // SAFETY: the handler only touches an atomic.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = resumed as extern "C" fn(libc::c_int) as libc::sighandler_t;
        libc::sigemptyset(&mut sa.sa_mask);
        sa.sa_flags = libc::SA_RESTART;
        libc::sigaction(libc::SIGCONT, &sa, std::ptr::null_mut());
    }
    for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: the handler only touches atomics, which is async-signal-safe.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = record as extern "C" fn(libc::c_int) as libc::sighandler_t;
            libc::sigemptyset(&mut sa.sa_mask);
            sa.sa_flags = libc::SA_RESTART;
            libc::sigaction(sig, &sa, std::ptr::null_mut());
        }
    }
}

/// How many signals have arrived so far.
pub fn count() -> usize {
    COUNT.load(Ordering::SeqCst)
}

/// The most recent signal.
pub fn last() -> i32 {
    LAST.load(Ordering::SeqCst)
}

/// The most recent signal, if any has arrived.
pub fn received() -> Option<i32> {
    (count() > 0).then(last)
}
