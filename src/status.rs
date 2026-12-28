//! `memgate status`: what is running and queued, machine-wide.

use std::io;
use std::time::Duration;

use serde_json::{json, Value};

use crate::cli::StatusArgs;
use crate::config::{self, Limits, Overrides, Settings};
use crate::job::now_ms;
use crate::ledger::{self, AdmitParams, Class, Decision, Entry, Ledger, State, Store, WaitReason};
use crate::live;
use crate::sys::{self, Proc};
use crate::terminal;
use crate::tree;
use crate::ui::{self, Screen};
use crate::units::{fmt_dur, fmt_size, short_size};

/// A job's RSS now, measured from its process tree when it has one.
pub fn live_rss(e: &Entry, procs: &[Proc]) -> u64 {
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
    let (now, ramp) = (now_ms(), s.ramp.as_millis() as u64);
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
                "class": e.class_at(now, ramp),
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
                "class": e.class_at(now, ramp),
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
            "heavy_slots": s.heavy_slots,
            "floor_bytes": s.floor,
            // Of heavy jobs; there was one kind before.
            "max_bytes": s.heavy.max,
            "start_bytes": s.heavy.start,
            "reserve_bytes": s.heavy.reserve,
            "light_max_bytes": s.light.max,
            "light_start_bytes": s.light.start,
            "light_reserve_bytes": s.light.reserve,
        },
        "running": running,
        "queued": queued,
    })
}

/// How the text report is drawn.
pub struct View {
    pub screen: Screen,
    pub home: Option<String>,
    pub now_ms: u64,
    /// `Settings::ramp`, for telling the class of older versions' jobs.
    pub ramp_ms: u64,
    /// The job marked with `>` (live view).
    pub selected: Option<u64>,
}

/// What the machine and the ledger looked like at one moment.
pub struct Sample {
    pub ledger: Ledger,
    pub procs: Vec<Proc>,
    pub total: u64,
    pub available: u64,
    pub now_ms: u64,
}

impl Sample {
    pub fn take(store: &Store) -> io::Result<Sample> {
        Ok(Sample {
            ledger: store.read()?,
            procs: sys::processes(),
            total: sys::total_memory(),
            available: sys::available_memory(),
            now_ms: now_ms(),
        })
    }
}

impl View {
    /// What the selected job's line starts with.
    pub fn marker(&self) -> String {
        self.screen.paint(ui::BOLD, "> ")
    }
}

fn plural(n: usize, one: &str) -> String {
    if n == 1 {
        format!("{n} {one}")
    } else {
        format!("{n} {one}s")
    }
}

/// Which project a job belongs to: the last two folders of its working
/// directory, or `repo (name)` inside a `.claude/worktrees/name` checkout.
pub fn place(cwd: &str, home: Option<&str>) -> String {
    if home == Some(cwd) {
        return "~".into();
    }
    if let Some((repo, rest)) = cwd.split_once("/.claude/worktrees/") {
        let repo = repo.rsplit('/').next().unwrap_or(repo);
        let name = rest.split('/').next().unwrap_or(rest);
        return format!("{repo} ({name})");
    }
    let inside = home
        .and_then(|h| cwd.strip_prefix(h))
        .filter(|rest| rest.starts_with('/'))
        .unwrap_or(cwd);
    let parts: Vec<&str> = inside.split('/').filter(|p| !p.is_empty()).collect();
    if parts.is_empty() {
        return cwd.to_string();
    }
    parts[parts.len().saturating_sub(2)..].join("/")
}

/// The command with the job's own folder as `./` and the home folder as `~/`.
pub fn short_command(e: &Entry, home: Option<&str>) -> String {
    let mut c = e.command.clone();
    for (dir, short) in [(Some(e.cwd.as_str()), "./"), (home, "~/")] {
        if let Some(d) = dir.filter(|d| d.len() > 1) {
            c = c.replace(&format!("{d}/"), short);
        }
    }
    c
}

/// What `head`, the first waiting job of its class, is waiting for. Its
/// `--start-gb` and `--gpu-slots` are not in the ledger, so this machine's
/// settings stand in.
fn why_waiting(l: &Ledger, head: &Entry, s: &Settings, available: u64, now_ms: u64) -> String {
    let ramp_ms = s.ramp.as_millis() as u64;
    let class = head.class_at(now_ms, ramp_ms);
    let limits = match class {
        Class::Light => s.light,
        Class::Heavy => s.heavy,
    };
    let params = AdmitParams {
        slots: if head.slots > 0 { head.slots } else { s.slots },
        heavy_slots: s.heavy_slots,
        need: limits.start.max(s.floor),
        ramp_ms,
        gpu_slots: s.gpu_slots,
    };
    match ledger::admit(l, head.id, available, &params, now_ms) {
        Decision::Admit => format!("the next {class} job should start any moment"),
        Decision::Wait(WaitReason::Slots { running, slots }) => {
            format!(
                "the next {class} job starts when a slot frees up ({running} of {slots} in use)"
            )
        }
        Decision::Wait(WaitReason::GpuSlots { running, slots }) => {
            format!("the next {class} job needs a GPU slot ({running} of {slots} in use)")
        }
        Decision::Wait(WaitReason::HeavySlots { running, slots }) => {
            format!("the next heavy job needs a heavy slot ({running} of {slots} in use)")
        }
        Decision::Wait(WaitReason::HeavyNext) => {
            "the next light job makes room for a heavy one".into()
        }
        // "Usable": without what jobs that just started have reserved.
        Decision::Wait(WaitReason::Memory { available, need }) => format!(
            "the next {class} job needs {} free, {} is usable",
            short_size(need),
            short_size(available)
        ),
        Decision::Wait(WaitReason::ExclusiveRunning) => {
            format!("an exclusive job is running; the next {class} job starts after it")
        }
        Decision::Wait(WaitReason::NeedsExclusive { running }) => format!(
            "the next job runs alone; it starts when {} ended",
            if running == 1 {
                "the running job has".to_string()
            } else {
                format!("all {running} running jobs have")
            }
        ),
        Decision::Wait(WaitReason::Queue { .. }) => {
            format!("the next {class} job may not pass the ones queued before it")
        }
    }
}

struct Column {
    title: &'static str,
    right: bool,
    style: &'static str,
}

const fn col(title: &'static str, right: bool, style: &'static str) -> Column {
    Column {
        title,
        right,
        style,
    }
}

const RUNNING: &[Column] = &[
    col("PID", true, ""),
    col("TIME", true, ""),
    col("MEMORY", true, ui::BOLD),
    col("PEAK", true, ui::DIM),
    col("FOLDER", false, ui::CYAN),
];
const WAITING: &[Column] = &[
    col("#", true, ui::DIM),
    col("PID", true, ""),
    col("WAITED", true, ""),
    col("FOLDER", false, ui::CYAN),
];

/// One line per job: `cells` in columns, then its tags and command, which
/// get the rest of the line.
fn table(v: &View, columns: &[Column], jobs: &[(&Entry, Vec<String>)]) -> String {
    let widths: Vec<usize> = columns
        .iter()
        .enumerate()
        .map(|(i, c)| {
            jobs.iter()
                .map(|(_, cells)| cells[i].chars().count())
                .chain([c.title.len()])
                .max()
                .unwrap_or(0)
        })
        .collect();
    let line = |cells: &[&str], styled: bool| {
        let mut out = String::new();
        for ((c, &w), cell) in columns.iter().zip(&widths).zip(cells) {
            let cell = if c.right {
                format!("{cell:>w$}")
            } else {
                format!("{cell:<w$}")
            };
            out += "  ";
            out += &if styled {
                v.screen.paint(c.style, &cell)
            } else {
                cell
            };
        }
        out + "  "
    };
    let titles: Vec<&str> = columns.iter().map(|c| c.title).collect();
    let head = line(&titles, false) + "COMMAND";
    let mut out = v.screen.paint(ui::DIM, &head) + "\n";
    let used: usize = widths.iter().map(|w| w + 2).sum::<usize>() + 2;
    for (e, cells) in jobs {
        let cells: Vec<&str> = cells.iter().map(String::as_str).collect();
        let row = line(&cells, true);
        // The first column is right-aligned, so its line starts with two plain spaces.
        out += &if v.selected == Some(e.id) {
            v.marker() + row.strip_prefix("  ").unwrap_or(&row)
        } else {
            row
        };
        let mut tag_len = 0;
        for (on, tag, style) in [
            (e.state == State::Killing, "[stopping]", ui::RED),
            (e.exclusive, "[exclusive]", ui::YELLOW),
            (
                e.class_at(v.now_ms, v.ramp_ms) == Class::Heavy,
                "[heavy]",
                ui::YELLOW,
            ),
            (e.gpu, "[gpu]", ui::YELLOW),
        ] {
            if on {
                out += &v.screen.paint(style, tag);
                out += " ";
                tag_len += tag.len() + 1;
            }
        }
        out += &match v.screen.width {
            Some(w) => {
                let command = ui::one_line(&short_command(e, v.home.as_deref()));
                ui::fit(&command, w.saturating_sub(used + tag_len).max(12))
            }
            None => ui::one_line(&e.command),
        };
        out += "\n";
    }
    out
}

pub fn text(sample: &Sample, s: &Settings, v: &View) -> String {
    let Sample {
        ledger: l,
        procs,
        total,
        available,
        ..
    } = sample;
    let (total, available) = (*total, *available);
    let (running, queue) = (l.running(), l.queue());
    let scr = &v.screen;
    let label = |name: &str| scr.paint(ui::BOLD, &format!("{name:<8}"));
    let ago = |ms: u64| fmt_dur(Duration::from_millis(v.now_ms.saturating_sub(ms)));
    let folder = |e: &Entry| {
        let cwd = ui::one_line(&e.cwd);
        match scr.width {
            Some(w) => ui::fit_tail(
                &place(&cwd, v.home.as_deref()),
                if w < 100 { 16 } else { 28 },
            ),
            None => cwd,
        }
    };
    let need = |l: &Limits| l.start.max(s.floor).max(l.reserve);
    let class = |e: &Entry| e.class_at(v.now_ms, v.ramp_ms);

    // Green: a light job can start. Yellow: jobs have to wait. Red: jobs get killed.
    let level = if available < s.floor {
        ui::RED
    } else if available < need(&s.light) {
        ui::YELLOW
    } else {
        ui::GREEN
    };
    let used = total.saturating_sub(available);
    let mut out = label("Memory");
    if scr.tty {
        const CELLS: u64 = 20;
        let full = (used * CELLS + total / 2)
            .checked_div(total)
            .unwrap_or(0)
            .min(CELLS) as usize;
        out += &scr.paint(level, &"█".repeat(full));
        out += &scr.paint(ui::DIM, &"░".repeat(CELLS as usize - full));
        out += "  ";
    }
    let free = format!("{} free", short_size(available));
    out += &format!(
        "{} of {}, {} used\n",
        scr.paint(level, &free),
        short_size(total),
        short_size(used)
    );

    out += &label("Slots");
    let heavy = running.iter().filter(|e| class(e) == Class::Heavy).count();
    let heavy_slots = s.heavy_slots.max(s.gpu_slots).min(s.slots);
    out += &format!(
        "{} of {} in use, heavy {heavy} of {heavy_slots}",
        running.len(),
        s.slots
    );
    if !queue.is_empty() {
        out += &format!(", {} waiting", plural(queue.len(), "job"));
    }
    out += "\n";
    let gpu_busy = running.iter().filter(|e| e.gpu).count();
    if gpu_busy > 0 || queue.iter().any(|e| e.gpu) {
        out += &label("GPU");
        out += &format!("{gpu_busy} of {} in use\n", s.gpu_slots);
    }
    for (name, l) in [("Light", &s.light), ("Heavy", &s.heavy)] {
        let limits = format!(
            "starts at {} free, killed at {}",
            short_size(need(l)),
            short_size(l.max)
        );
        out += &label(name);
        out += &scr.paint(ui::DIM, &limits);
        out += "\n";
    }
    out += &label("Floor");
    let floor = format!(
        "under {} free, the newest job is killed, light ones first",
        short_size(s.floor)
    );
    out += &scr.paint(ui::DIM, &floor);
    out += "\n\n";

    if running.is_empty() && queue.is_empty() {
        return out + "No jobs running or waiting.\n";
    }
    if !running.is_empty() {
        out += &scr.paint(ui::BOLD, "Running");
        out += "\n";
        let jobs: Vec<_> = running
            .iter()
            .map(|&e| {
                let rss = live_rss(e, procs);
                let cells = vec![
                    e.owner_pid.to_string(),
                    e.started_ms.map(ago).unwrap_or_default(),
                    fmt_size(rss),
                    fmt_size(e.peak.max(rss)),
                    folder(e),
                ];
                (e, cells)
            })
            .collect();
        out += &table(v, RUNNING, &jobs);
    }
    if !queue.is_empty() {
        if !running.is_empty() {
            out += "\n";
        }
        out += &scr.paint(ui::BOLD, "Waiting");
        for (i, c) in [Class::Light, Class::Heavy]
            .into_iter()
            .filter_map(|c| queue.iter().find(|e| class(e) == c))
            .enumerate()
        {
            out += if i == 0 { ": " } else { "         " };
            out += &why_waiting(l, c, s, available, v.now_ms);
            out += "\n";
        }
        let jobs: Vec<_> = queue
            .iter()
            .enumerate()
            .map(|(i, &e)| {
                let cells = vec![
                    (i + 1).to_string(),
                    e.owner_pid.to_string(),
                    ago(e.queued_ms),
                    folder(e),
                ];
                (e, cells)
            })
            .collect();
        out += &table(v, WAITING, &jobs);
    }
    out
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
    let screen = Screen::stdout();
    let home = std::env::var("HOME").ok().filter(|h| h.len() > 1);
    let dumb = std::env::var_os("TERM").is_none_or(|t| t == "dumb");
    if screen.tty && !dumb && !(a.json || a.wide || a.once) && terminal::is_interactive() {
        let every = Duration::from_secs_f64(a.interval.clamp(0.1, 3600.0));
        return live::run(&store, &settings, home, every);
    }
    let sample = match Sample::take(&store) {
        Ok(s) => s,
        Err(e) => {
            note!("memgate: cannot read the ledger: {e}");
            return 1;
        }
    };
    if a.json {
        let dir = store.dir().display().to_string();
        let Sample {
            ledger,
            procs,
            total,
            available,
            ..
        } = &sample;
        let v = report(ledger, &settings, *total, *available, procs, &dir);
        println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
    } else {
        let view = View {
            screen: Screen {
                width: screen.width.filter(|_| !a.wide),
                ..screen
            },
            home,
            now_ms: sample.now_ms,
            ramp_ms: settings.ramp.as_millis() as u64,
            selected: None,
        };
        ui::print(&text(&sample, &settings, &view));
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Machine;
    use crate::units::GIB;

    fn e(id: u64, state: State) -> Entry {
        Entry {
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
            class: None,
        }
    }

    const PIPED: Screen = Screen {
        tty: false,
        color: false,
        width: None,
    };

    /// `text` on a 24 GB machine (4 slots, 1 heavy) with 13 GB available, two minutes in.
    fn shown(entries: Vec<Entry>, screen: Screen) -> String {
        let sample = Sample {
            ledger: Ledger {
                entries,
                ..Default::default()
            },
            procs: Vec::new(),
            total: 24 * GIB,
            available: 13 * GIB,
            now_ms: 125_000,
        };
        let s = Settings::defaults(Machine {
            total: 24 * GIB,
            cpus: 8,
        });
        let v = View {
            screen,
            home: Some("/Users/me".into()),
            now_ms: 125_000,
            ramp_ms: 60_000,
            selected: Some(4),
        };
        text(&sample, &s, &v)
    }

    fn cargo(id: u64, state: State) -> Entry {
        Entry {
            command: format!("sh /Users/me/code/app/run.sh {}", "--flag ".repeat(40)),
            cwd: "/Users/me/code/app".into(),
            exclusive: false,
            gpu: false,
            slots: 2,
            ..e(id, state)
        }
    }

    #[test]
    fn piped_text_is_plain_and_complete() {
        let jobs = vec![
            cargo(3, State::Running),
            cargo(4, State::Running),
            cargo(5, State::Waiting),
        ];
        let t = shown(jobs.clone(), PIPED);
        assert!(
            t.starts_with("Memory  13 GB free of 24 GB, 11 GB used\n"),
            "{t}"
        );
        assert!(
            t.contains("Slots   2 of 4 in use, heavy 0 of 1, 1 job waiting\n"),
            "{t}"
        );
        assert!(
            t.contains("Waiting: the next light job starts when a slot frees up (2 of 2 in use)\n"),
            "{t}"
        );
        assert_eq!(t.matches(&jobs[0].command).count(), 3, "{t}");
        assert_eq!(t.matches("\n> ").count(), 1, "job 4 is selected: {t}");
        assert!(t.contains("  /Users/me/code/app  "), "{t}");
        assert!(!t.contains('\x1b') && !t.contains('█'), "{t}");
    }

    #[test]
    fn terminal_text_fits_the_width() {
        for width in [80, 100, 140] {
            let screen = Screen {
                tty: true,
                color: false,
                width: Some(width),
            };
            let mut multi = cargo(5, State::Waiting);
            multi.command = "sh -c 'a\nb'".into();
            let t = shown(vec![cargo(3, State::Running), multi], screen);
            for line in t.lines() {
                assert!(line.chars().count() <= width, "{width}: {line}");
            }
            assert!(t.contains("  code/app  sh ./run.sh --flag"), "{t}");
            assert!(t.contains("sh -c 'a b'\n"), "{t}");
            assert!(t.contains('█') && !t.contains('\x1b'), "{t}");
        }
    }

    #[test]
    fn tags_and_reasons() {
        let mut alone = e(2, State::Waiting);
        let t = shown(vec![e(1, State::Running), alone.clone()], PIPED);
        assert!(t.contains("GPU     1 of 1 in use\n"), "{t}");
        assert!(t.contains("  [heavy] [gpu] job 1\n"), "{t}");
        assert!(t.contains("  [exclusive] job 2\n"), "{t}");
        assert!(
            t.contains("the next job runs alone; it starts when the running job has ended"),
            "{t}"
        );
        alone.exclusive = false;
        alone.reserve = 20 * GIB;
        let t = shown(vec![alone], PIPED);
        assert!(
            t.contains("the next heavy job needs 20 GB free, 13 GB is usable"),
            "{t}"
        );
        assert!(!t.contains("Running"), "{t}");
        assert!(shown(vec![], PIPED).ends_with("\n\nNo jobs running or waiting.\n"));
    }

    #[test]
    fn each_class_has_its_reason() {
        let mut heavy = cargo(3, State::Running);
        heavy.class = Some(Class::Heavy);
        let mut next = cargo(4, State::Waiting);
        next.class = Some(Class::Heavy);
        next.slots = 4;
        let mut light = cargo(5, State::Waiting);
        light.reserve = 20 * GIB;
        light.class = Some(Class::Light);
        light.slots = 4;
        let t = shown(vec![heavy, next, light], PIPED);
        assert!(
            t.contains(
                "Waiting: the next light job needs 20 GB free, 13 GB is usable\n         \
                 the next heavy job needs a heavy slot (1 of 1 in use)\n"
            ),
            "{t}"
        );
        assert!(t.contains("in use, heavy 1 of 1, 2 jobs waiting"), "{t}");
        assert_eq!(t.matches("[heavy] ").count(), 2, "{t}");
        assert!(
            t.contains("Light   starts at 4.4 GB free, killed at 4 GB\n"),
            "{t}"
        );
    }

    #[test]
    fn folders() {
        let p = |cwd| place(cwd, Some("/Users/me"));
        assert_eq!(p("/Users/me"), "~");
        assert_eq!(p("/Users/me/code"), "code");
        assert_eq!(p("/Users/me/code/app/web"), "app/web");
        assert_eq!(
            p("/Users/me/code/app/.claude/worktrees/tls/sub"),
            "app (tls)"
        );
        assert_eq!(p("/Users/meg/x"), "meg/x");
        assert_eq!(p("/"), "/");
    }

    #[test]
    fn json_shape() {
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
        assert_eq!(v["settings"]["slots"], 2);
        assert_eq!(v["settings"]["max_bytes"], 8 * GIB);
        assert_eq!(v["settings"]["light_max_bytes"], 4 * GIB);
        assert_eq!(v["running"][0]["class"], "heavy", "it uses the GPU");
        assert_eq!(v["queued"][0]["class"], "light");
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
