//! A job's processes: the leader, its process group, and every descendant.

use std::collections::{HashMap, HashSet};

use crate::sys::{self, Proc};

/// Members of the job led by `leader`: the leader, every process in its
/// process group (which keeps orphaned grandchildren), and all descendants
/// of those (which catches children that moved to a new group or session).
pub fn members(procs: &[Proc], leader: i32) -> Vec<Proc> {
    let mut kids: HashMap<i32, Vec<usize>> = HashMap::new();
    for (i, p) in procs.iter().enumerate() {
        kids.entry(p.ppid).or_default().push(i);
    }
    let mut stack: Vec<usize> = procs
        .iter()
        .enumerate()
        .filter(|(_, p)| p.pid == leader || p.pgid == leader)
        .map(|(i, _)| i)
        .collect();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    while let Some(i) = stack.pop() {
        let p = procs[i];
        if !seen.insert(p.pid) {
            continue;
        }
        out.push(p);
        if let Some(k) = kids.get(&p.pid) {
            stack.extend(k);
        }
    }
    out
}

pub fn total_rss(members: &[Proc]) -> u64 {
    members.iter().map(|p| p.rss).sum()
}

/// Sends `sig` to the job's process group and to each listed member that is
/// still the same process. Stopped processes are continued so they can act
/// on the signal.
pub fn signal(leader: i32, members: &[Proc], sig: libc::c_int) {
    if leader <= 1 {
        return;
    }
    let me = std::process::id() as i32;
    // SAFETY: kill/killpg have no memory-safety preconditions; leader > 1 so
    // this never targets our own group (pgid 0) or every process (-1).
    unsafe {
        libc::killpg(leader, sig);
        for p in members {
            if p.pid > 1 && p.pid != me && sys::is_alive(p.pid, p.start) {
                libc::kill(p.pid, sig);
                if sig != libc::SIGKILL && sig != libc::SIGCONT {
                    libc::kill(p.pid, libc::SIGCONT);
                }
            }
        }
        if sig != libc::SIGKILL && sig != libc::SIGCONT {
            libc::killpg(leader, libc::SIGCONT);
        }
    }
}

/// Members now, plus earlier members that are still alive but are no longer
/// linked to the tree (their parent exited and they were reparented).
pub fn current_with(leader: i32, earlier: &[Proc]) -> Vec<Proc> {
    let mut now = members(&sys::processes(), leader);
    for p in earlier {
        if !now.iter().any(|q| q.pid == p.pid) && sys::is_alive(p.pid, p.start) {
            now.push(*p);
        }
    }
    now
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(pid: i32, ppid: i32, pgid: i32, rss: u64) -> Proc {
        Proc {
            pid,
            ppid,
            pgid,
            rss,
            start: 0,
        }
    }

    #[test]
    fn members_follow_children_and_group() {
        let procs = vec![
            p(1, 0, 1, 0),
            p(50, 1, 50, 100),     // the shell running memgate
            p(100, 50, 100, 10),   // job leader
            p(101, 100, 100, 20),  // child
            p(102, 101, 102, 30),  // grandchild in its own group
            p(103, 1, 100, 40),    // orphan reparented to init, still in the group
            p(104, 103, 104, 50),  // its child
            p(200, 50, 200, 1000), // unrelated
        ];
        let mut ids: Vec<i32> = members(&procs, 100).iter().map(|p| p.pid).collect();
        ids.sort();
        assert_eq!(ids, vec![100, 101, 102, 103, 104]);
        assert_eq!(total_rss(&members(&procs, 100)), 150);
        assert!(members(&procs, 999).is_empty());
    }

    #[test]
    fn members_tolerate_cycles() {
        // Snapshots are not atomic; a pid reused mid-scan could look like a loop.
        let procs = vec![p(10, 11, 10, 1), p(11, 10, 10, 1)];
        assert_eq!(members(&procs, 10).len(), 2);
    }
}
