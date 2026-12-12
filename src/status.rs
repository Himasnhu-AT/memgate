//! `memgate status`: what is running and queued, machine-wide.

use std::time::Duration;

use serde_json::{json, Value};

use crate::cli::StatusArgs;
use crate::config::{self, Overrides, Settings};
use crate::job::now_ms;
use crate::ledger::{Entry, Ledger};
use crate::sys::{self, Proc};
use crate::tree;
use crate::units::{fmt_dur, fmt_size};

/// A job's RSS now, measured from its process tree when it has one.
fn live_rss(e: &Entry, procs: &[Proc]) -> u64 {
    match e.child_pid {
        Some(pid) => tree::total_rss(&tree::members(procs, pid)),
        None => e.rss,
    }
}

pub fn report(
    l: &Ledger,
    s: &Settings,
    total: u64,
    available: u64,
    procs: &[Proc],
    dir: &str,
) -> Value {
    let running: Vec<Value> = l
        .running()
        .iter()
        .map(|e| {
            json!({
                "id": e.id,
                "pid": e.owner_pid,
                "child_pid": e.child_pid,
                "state": e.state,
                "command": e.command,
                "cwd": e.cwd,
                "exclusive": e.exclusive,
                "queued_ms": e.queued_ms,
                "started_ms": e.started_ms,
                "rss_bytes": live_rss(e, procs),
                "peak_bytes": e.peak.max(live_rss(e, procs)),
                "reserve_bytes": e.reserve,
                "slots": e.slots,
                "gpu": e.gpu,
            })
        })
        .collect();
    let queued: Vec<Value> = l
        .queue()
        .iter()
        .enumerate()
        .map(|(i, e)| {
            json!({
                "id": e.id,
                "position": i + 1,
                "pid": e.owner_pid,
                "command": e.command,
                "cwd": e.cwd,
                "exclusive": e.exclusive,
                "queued_ms": e.queued_ms,
                "reserve_bytes": e.reserve,
                "gpu": e.gpu,
            })
        })
        .collect();
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "state_dir": dir,
        "total_bytes": total,
        "available_bytes": available,
        "settings": {
            "slots": s.slots,
            "gpu_slots": s.gpu_slots,
            "gpu_running": l.running().iter().filter(|e| e.gpu).count(),
            "max_bytes": s.max,
            "floor_bytes": s.floor,
            "start_bytes": s.start,
            "reserve_bytes": s.reserve,
        },
        "running": running,
        "queued": queued,
    })
}

fn ago(ms: u64) -> String {
    fmt_dur(Duration::from_millis(now_ms().saturating_sub(ms)))
}

fn print_text(l: &Ledger, s: &Settings, total: u64, available: u64, procs: &[Proc]) {
    let running = l.running();
    println!(
        "available {} of {} (floor {}, start {}) · {} of {} slots in use",
        fmt_size(available),
        fmt_size(total),
        fmt_size(s.floor),
        fmt_size(s.start),
        running.len(),
        s.slots
    );
    let gpu_busy = running.iter().filter(|e| e.gpu).count();
    if gpu_busy > 0 || l.queue().iter().any(|e| e.gpu) {
        println!("gpu lane: {gpu_busy} of {} slots in use", s.gpu_slots);
    }
    if running.is_empty() && l.queue().is_empty() {
        println!("no jobs");
        return;
    }
    if !running.is_empty() {
        println!("running:");
        for e in &running {
            let rss = live_rss(e, procs);
            println!(
                "  [{}] pid {:<7} rss {:>9}  peak {:>9}  {:>7}  {}{}{}{}",
                e.id,
                e.owner_pid,
                fmt_size(rss),
                fmt_size(e.peak.max(rss)),
                e.started_ms.map(ago).unwrap_or_default(),
                e.command,
                if e.exclusive { "  [exclusive]" } else { "" },
                if e.gpu { "  [gpu]" } else { "" },
                if e.state == crate::ledger::State::Killing {
                    "  [stopping]"
                } else {
                    ""
                },
            );
        }
    }
    let queue = l.queue();
    if !queue.is_empty() {
        println!("queued:");
        for (i, e) in queue.iter().enumerate() {
            println!(
                "  {}. [{}] pid {:<7} waiting {:>7}  {}{}{}",
                i + 1,
                e.id,
                e.owner_pid,
                ago(e.queued_ms),
                e.command,
                if e.exclusive { "  [exclusive]" } else { "" },
                if e.gpu { "  [gpu]" } else { "" },
            );
        }
    }
}

pub fn main(a: StatusArgs) -> i32 {
    let settings = match config::load(&Overrides::default(), None) {
        Ok(r) => r.settings,
        Err(e) => {
            note!("memgate: {e}");
            return 2;
        }
    };
    let store = match crate::open_store() {
        Ok(s) => s,
        Err(e) => {
            note!("memgate: {e}");
            return 1;
        }
    };
    let ledger = match store.read() {
        Ok(l) => l,
        Err(e) => {
            note!("memgate: cannot read the ledger: {e}");
            return 1;
        }
    };
    let procs = sys::processes();
    let (total, available) = (sys::total_memory(), sys::available_memory());
    if a.json {
        let dir = store.dir().display().to_string();
        let v = report(&ledger, &settings, total, available, &procs, &dir);
        println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
    } else {
        print_text(&ledger, &settings, total, available, &procs);
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Machine;
    use crate::ledger::State;
    use crate::units::GIB;

    #[test]
    fn json_shape() {
        let e = |id, state| Entry {
            id,
            owner_pid: 10,
            owner_start: 1,
            state,
            exclusive: id == 2,
            command: format!("job {id}"),
            cwd: "/w".into(),
            queued_ms: 5,
            started_ms: (state == State::Running).then_some(6),
            reserve: GIB,
            child_pid: None,
            child_start: None,
            rss: 123,
            peak: 456,
            kill_request: None,
            slots: 1,
            gpu: id == 1,
        };
        let l = Ledger {
            entries: vec![
                e(1, State::Running),
                e(3, State::Waiting),
                e(2, State::Waiting),
            ],
            ..Default::default()
        };
        let s = Settings::defaults(Machine {
            total: 16 * GIB,
            cpus: 4,
        });
        let v = report(&l, &s, 16 * GIB, 8 * GIB, &[], "/state");
        assert_eq!(v["available_bytes"], 8 * GIB);
        assert_eq!(v["settings"]["slots"], 1);
        assert_eq!(v["running"][0]["rss_bytes"], 123);
        assert_eq!(v["running"][0]["peak_bytes"], 456);
        assert_eq!(v["running"][0]["state"], "running");
        assert_eq!(v["running"][0]["gpu"], true);
        assert_eq!(v["settings"]["gpu_slots"], 1);
        assert_eq!(v["settings"]["gpu_running"], 1);
        assert_eq!(v["queued"][0]["gpu"], false);
        let q = v["queued"].as_array().unwrap();
        assert_eq!(q.len(), 2);
        assert_eq!(q[0]["id"], 2, "queue is in ticket order");
        assert_eq!(q[0]["position"], 1);
        assert_eq!(q[0]["exclusive"], true);
    }
}
