//! Settings and where each one came from.
//!
//! Precedence: command-line flags, then `MEMGATE_*` environment variables,
//! then the selected `[profile.NAME]` table of the config file, then the
//! file's top level, then defaults derived from the machine's RAM and CPUs.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use crate::ledger::Class;
use crate::units::{fmt_size, parse_count, parse_secs, parse_size, GIB};

/// Values given on the command line. `None` means "not given".
#[derive(Debug, Clone, Default)]
pub struct Overrides {
    pub max: Option<u64>,
    pub floor: Option<u64>,
    pub start: Option<u64>,
    pub reserve: Option<u64>,
    pub slots: Option<usize>,
    pub ramp_secs: Option<f64>,
    pub grace_secs: Option<f64>,
    pub jobs: Option<usize>,
    pub test_threads: Option<usize>,
    pub env: Option<bool>,
    pub retry: Option<u32>,
    pub gpu: Option<bool>,
    pub gpu_slots: Option<usize>,
    pub max_secs: Option<f64>,
    pub hang_gate: Option<bool>,
    pub stall_secs: Option<f64>,
    pub gpu_leak_count: Option<usize>,
    pub gpu_growth: Option<u64>,
    pub gpu_growth_secs: Option<f64>,
    pub class: Option<Class>,
    pub heavy_slots: Option<usize>,
}

/// The memory limits of one class of jobs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub max: u64,
    pub start: u64,
    pub reserve: u64,
}

/// Settings for one job: `max`, `start`, `reserve` and `jobs` are those of its class.
#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub class: Class,
    /// Why the job is heavy, to finish "heavy because ..."; empty for a light job.
    pub class_why: String,
    pub light: Limits,
    pub heavy: Limits,
    /// Heavy jobs allowed at once, machine-wide, within `slots`.
    pub heavy_slots: usize,
    /// Kill a job whose process tree RSS passes this.
    pub max: u64,
    /// Kill the newest job when available memory drops under this.
    pub floor: u64,
    /// Start a job only when this much is available (after reservations).
    pub start: u64,
    /// Memory a starting job claims until it has grown into it or `ramp` passes.
    pub reserve: u64,
    /// Guarded jobs allowed at once, machine-wide.
    pub slots: usize,
    pub ramp: Duration,
    /// Time between SIGTERM and SIGKILL.
    pub grace: Duration,
    /// How often memory is checked.
    pub poll: Duration,
    /// Pause between machine-pressure kills, so freed memory shows up first.
    pub settle: Duration,
    pub jobs: usize,
    pub test_threads: usize,
    /// Set the environment defaults for build tools and test runners.
    pub env_defaults: bool,
    /// Re-queues after a machine-pressure kill.
    pub retry: u32,
    /// This job uses the GPU: it takes one of the machine-wide GPU slots.
    pub gpu: bool,
    /// GPU jobs allowed at once, machine-wide.
    pub gpu_slots: usize,
    /// Kill a job that has been running this long (wall clock); `None` = no limit.
    pub max_secs: Option<Duration>,
    /// The hang gate (kernel GPU-leak watcher, stall detector, GPU growth guard).
    pub hang_gate: bool,
    /// A monitor tick later than this means the machine is hanging; zero = detector off.
    pub stall: Duration,
    /// Kill the job when the kernel reports a GPU resource leak of at least this count.
    pub gpu_leak_count: u64,
    /// A GPU job whose memory grows by more than this within `gpu_growth_window` is
    /// runaway; 0 = guard off.
    pub gpu_growth: u64,
    pub gpu_growth_window: Duration,
    /// `--jobs` / `--test-threads` were given on the command line: they
    /// override inherited variables. Other sources only fill unset ones.
    pub jobs_forced: bool,
    pub test_threads_forced: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct Machine {
    pub total: u64,
    pub cpus: usize,
}

/// Settings the config file (and `MEMGATE_<KEY>`) may hold, with a short
/// description used by `memgate config init`.
pub const KEYS: &[(&str, &str)] = &[
    (
        "class",
        "light, heavy or auto: heavy with --gpu or a --max-gb over light_max_gb, else light.",
    ),
    (
        "light_max_gb",
        "Kill a light job when its memory passes this (--max-gb sets it for one job).",
    ),
    (
        "light_reserve_gb",
        "Memory to expect of a new light job; it starts when this and floor_gb are free.",
    ),
    ("max_gb", "Kill a heavy job when its memory passes this."),
    (
        "floor_gb",
        "When available memory drops under this, kill the newest job, light ones first.",
    ),
    (
        "start_gb",
        "Start a heavy job only when this much memory is available.",
    ),
    (
        "reserve_gb",
        "Memory a new heavy job claims while ramping up (defaults to start_gb).",
    ),
    ("slots", "Jobs allowed at once, machine-wide."),
    ("heavy_slots", "Of those, heavy jobs allowed at once."),
    ("ramp_secs", "Seconds a new job's reservation counts."),
    (
        "grace_secs",
        "Seconds between SIGTERM and SIGKILL when stopping a job.",
    ),
    (
        "jobs",
        "CARGO_BUILD_JOBS, CMAKE_BUILD_PARALLEL_LEVEL and GOMAXPROCS, when not already set.",
    ),
    (
        "test_threads",
        "Threads for cargo test, nextest, vitest and pytest -n auto, when not already set.",
    ),
    (
        "env",
        "Set the variables of jobs and test_threads, and CARGO_INCREMENTAL=0, when unset.",
    ),
    (
        "retry",
        "Re-queue a job up to this many times after a low-memory kill.",
    ),
    (
        "gpu",
        "Mark jobs as GPU jobs: they take one of the machine-wide gpu_slots.",
    ),
    (
        "gpu_slots",
        "GPU jobs allowed at once, machine-wide (each also takes a normal slot).",
    ),
    (
        "max_secs",
        "Kill a job after it has run this many seconds (0 means no limit).",
    ),
    (
        "hang_gate",
        "Hang gate: kill a job on a kernel GPU-leak report, a system stall, or runaway GPU memory (default on for macOS).",
    ),
    (
        "stall_secs",
        "Hang gate: a monitor tick this many seconds late means the machine is hanging (0 turns the stall detector off).",
    ),
    (
        "gpu_leak_count",
        "Hang gate: kill a job in whose tree the kernel reports a GPU resource leak of at least this count.",
    ),
    (
        "gpu_growth_gb",
        "Hang gate: kill a GPU job whose memory grows by more than this within gpu_growth_secs (0 turns the guard off).",
    ),
    (
        "gpu_growth_secs",
        "Hang gate: the window for gpu_growth_gb.",
    ),
];

impl Settings {
    /// Defaults for a light job, scaled to the machine. On a 24 GB Mac with 8+
    /// cores: 4 slots, 1 of them heavy; light jobs start at 4.4 GB, are killed
    /// at 4 GB and get 4 build jobs; heavy ones 6 GB, 12 GB and 6.
    pub fn defaults(m: Machine) -> Settings {
        let t = m.total as f64;
        let gb = t / GIB as f64;
        let cpus = m.cpus.max(1);
        let start = (t * 0.25) as u64;
        let heavy = Limits {
            max: m.total / 2,
            start,
            reserve: start,
        };
        let floor = ((t * 0.10).round() as u64).max(GIB.min(m.total / 4));
        let reserve = (2 * GIB).min(m.total / 12);
        let light = Limits {
            max: (4 * GIB).min(heavy.max),
            start: floor + reserve,
            reserve,
        };
        Settings {
            class: Class::Light,
            class_why: String::new(),
            light,
            heavy,
            heavy_slots: 1,
            max: light.max,
            floor,
            start: light.start,
            reserve: light.reserve,
            // Each job may use several cores.
            slots: ((gb / 6.0) as usize).clamp(1, (cpus / 2).max(2)),
            ramp: Duration::from_secs(60),
            grace: Duration::from_secs(5),
            poll: Duration::from_secs(1),
            settle: Duration::from_secs(3),
            jobs: default_jobs(m, Class::Light),
            test_threads: ((gb / 6.0) as usize).clamp(1, cpus),
            env_defaults: true,
            retry: 0,
            gpu: false,
            gpu_slots: 1,
            max_secs: None,
            hang_gate: cfg!(target_os = "macos"),
            stall: Duration::from_secs(3),
            gpu_leak_count: 400_000,
            gpu_growth: 2 * GIB,
            gpu_growth_window: Duration::from_secs(10),
            jobs_forced: false,
            test_threads_forced: false,
        }
    }
}

/// Compiler processes for one job: fewer for a light one, which has company.
fn default_jobs(m: Machine, class: Class) -> usize {
    let gb = m.total as f64 / GIB as f64;
    let each = match class {
        Class::Light => 6.0,
        Class::Heavy => 4.0,
    };
    ((gb / each) as usize).clamp(1, m.cpus.max(1))
}

/// Where a setting's value came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    Flag,
    Env(String),
    Profile(String),
    File,
    Default,
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Source::Flag => write!(f, "flag"),
            Source::Env(var) => write!(f, "env {var}"),
            Source::Profile(p) => write!(f, "profile {p}"),
            Source::File => write!(f, "file"),
            Source::Default => write!(f, "default"),
        }
    }
}

/// One table of the config file: key to value as text.
pub type Layer = BTreeMap<String, String>;

/// A parsed config file.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FileConfig {
    pub base: Layer,
    pub profiles: BTreeMap<String, Layer>,
}

/// Effective settings plus, for each key, its value as shown and its source.
#[derive(Debug, Clone)]
pub struct Resolved {
    pub settings: Settings,
    pub profile: Option<String>,
    pub sources: Vec<(&'static str, String, Source)>,
}

impl Resolved {
    #[cfg(test)]
    pub fn source(&self, key: &str) -> Option<&Source> {
        self.sources
            .iter()
            .find(|(k, _, _)| *k == key)
            .map(|(_, _, s)| s)
    }
}

/// Looks up an environment variable.
pub type Lookup<'a> = &'a dyn Fn(&str) -> Option<String>;

pub fn parse_bool(s: &str) -> Result<bool, String> {
    match s.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err(format!("`{s}` is not true or false")),
    }
}

/// `light`, `heavy`, or `auto` for `None`.
fn parse_class(s: &str) -> Result<Option<Class>, String> {
    match s.trim().to_ascii_lowercase().as_str() {
        "light" => Ok(Some(Class::Light)),
        "heavy" => Ok(Some(Class::Heavy)),
        "auto" => Ok(None),
        _ => Err(format!("`{s}` is not light, heavy or auto")),
    }
}

fn parse_retry(s: &str) -> Result<u32, String> {
    s.trim()
        .parse()
        .map_err(|_| format!("`{s}` is not a whole number"))
}

fn toml_scalar(key: &str, v: &toml::Value) -> Result<String, String> {
    match v {
        toml::Value::Integer(i) => Ok(i.to_string()),
        toml::Value::Float(f) => Ok(f.to_string()),
        toml::Value::String(s) => Ok(s.clone()),
        toml::Value::Boolean(b) => Ok(b.to_string()),
        _ => Err(format!("`{key}` must be a number, string or boolean")),
    }
}

fn layer(table: &toml::Table, ctx: &str) -> Result<Layer, String> {
    let mut out = Layer::new();
    for (k, v) in table {
        if !KEYS.iter().any(|(name, _)| name == k) {
            return Err(format!("unknown key `{k}`{ctx}"));
        }
        out.insert(k.clone(), toml_scalar(k, v)?);
    }
    Ok(out)
}

/// Parses the config file's TOML. Unknown keys are errors naming the key.
pub fn parse_file(text: &str) -> Result<FileConfig, String> {
    let mut table: toml::Table = text.parse().map_err(|e: toml::de::Error| {
        let msg = e.message().trim().to_string();
        match e.span() {
            Some(span) => format!(
                "line {}: {msg}",
                text[..span.start].matches('\n').count() + 1
            ),
            None => msg,
        }
    })?;
    let mut cfg = FileConfig::default();
    if let Some(p) = table.remove("profile") {
        let toml::Value::Table(profiles) = p else {
            return Err("`profile` must be a table of profiles, like [profile.release]".into());
        };
        for (name, body) in profiles {
            let toml::Value::Table(body) = body else {
                return Err(format!(
                    "`profile.{name}` must be a table, like [profile.{name}]"
                ));
            };
            cfg.profiles.insert(
                name.clone(),
                layer(&body, &format!(" in [profile.{name}]"))?,
            );
        }
    }
    cfg.base = layer(&table, "")?;
    Ok(cfg)
}

/// Older variable names still read after `MEMGATE_*`, so existing setups
/// keep working; not documented.
fn legacy_var(key: &str) -> String {
    match key {
        "max_gb" | "floor_gb" | "start_gb" | "slots" => {
            format!("MEMGUARD_{}", key.to_ascii_uppercase())
        }
        _ => String::new(),
    }
}

struct Sources<'a> {
    env: Lookup<'a>,
    profile: Option<(&'a str, &'a Layer)>,
    file: &'a Layer,
    seen: Vec<(&'static str, String, Source)>,
}

impl Sources<'_> {
    /// The first of: the flag, `MEMGATE_<KEY>`, the profile's key, the
    /// file's key, the default. Records the value and its source.
    fn pick<T>(
        &mut self,
        key: &'static str,
        flag: Option<T>,
        default: T,
        parse: impl Fn(&str) -> Result<T, String>,
        show: impl Fn(&T) -> String,
    ) -> Result<T, String> {
        let var = format!("MEMGATE_{}", key.to_ascii_uppercase());
        let from_env = [var.clone(), legacy_var(key)]
            .into_iter()
            .filter(|v| !v.is_empty())
            .find_map(|v| {
                (self.env)(&v)
                    .filter(|x| !x.trim().is_empty())
                    .map(|x| (v, x))
            });
        let (value, source) = if let Some(v) = flag {
            (v, Source::Flag)
        } else if let Some((var, v)) = from_env {
            let parsed = parse(&v).map_err(|e| format!("{var}: {e}"))?;
            (parsed, Source::Env(var))
        } else if let Some((name, v)) = self
            .profile
            .and_then(|(name, l)| l.get(key).map(|v| (name, v)))
        {
            let parsed = parse(v).map_err(|e| format!("[profile.{name}] `{key}`: {e}"))?;
            (parsed, Source::Profile(name.to_string()))
        } else if let Some(v) = self.file.get(key) {
            (parse(v).map_err(|e| format!("`{key}`: {e}"))?, Source::File)
        } else {
            (default, Source::Default)
        };
        self.seen.push((key, show(&value), source));
        Ok(value)
    }

    fn source(&self, key: &str) -> Option<&Source> {
        self.seen.iter().find(|(k, ..)| *k == key).map(|s| &s.2)
    }

    /// Whether `key` was set for this job (by a flag, the environment or a
    /// profile) and not for every job.
    fn chosen(&self, key: &str) -> bool {
        matches!(
            self.source(key),
            Some(Source::Flag | Source::Env(_) | Source::Profile(_))
        )
    }
}

fn size(b: &u64) -> String {
    fmt_size(*b)
}

fn plain<T: ToString>(v: &T) -> String {
    v.to_string()
}

fn secs_shown(s: &f64) -> String {
    format!("{s}s")
}

fn secs_or_off(s: &f64) -> String {
    if *s > 0.0 {
        secs_shown(s)
    } else {
        "off".to_string()
    }
}

fn size_or_off(b: &u64) -> String {
    if *b > 0 {
        fmt_size(*b)
    } else {
        "off".to_string()
    }
}

fn secs_or_none(s: &f64) -> String {
    if *s > 0.0 {
        secs_shown(s)
    } else {
        "none".to_string()
    }
}

/// Merges flags, environment, profile, config file and defaults.
pub fn resolve(
    o: &Overrides,
    env: Lookup,
    file: &FileConfig,
    profile: Option<&str>,
    m: Machine,
) -> Result<Resolved, String> {
    let profile_layer = match profile {
        None => None,
        Some(name) => match file.profiles.get(name) {
            Some(l) => Some((name, l)),
            None if file.profiles.is_empty() => {
                return Err(format!(
                    "unknown profile `{name}`: the config file defines no profiles"
                ))
            }
            None => {
                let names: Vec<&str> = file.profiles.keys().map(String::as_str).collect();
                return Err(format!(
                    "unknown profile `{name}` (defined: {})",
                    names.join(", ")
                ));
            }
        },
    };
    let d = Settings::defaults(m);
    let mut src = Sources {
        env,
        profile: profile_layer,
        file: &file.base,
        seen: Vec::new(),
    };
    let class = src.pick(
        "class",
        o.class.map(Some),
        None,
        parse_class,
        |c: &Option<Class>| c.map_or("auto".into(), |c| c.to_string()),
    )?;
    let max = src.pick("max_gb", o.max, d.heavy.max, parse_size, size)?;
    let floor = src.pick("floor_gb", o.floor, d.floor, parse_size, size)?;
    let start = src.pick("start_gb", o.start, d.heavy.start, parse_size, size)?;
    // A job claims what it asked to have free unless told otherwise.
    let reserve = src.pick("reserve_gb", o.reserve, start, parse_size, size)?;
    let heavy = Limits {
        max,
        start,
        reserve,
    };
    let slots = src.pick("slots", o.slots, d.slots, parse_count, plain)?;
    let heavy_slots = src.pick(
        "heavy_slots",
        o.heavy_slots,
        d.heavy_slots,
        parse_count,
        plain,
    )?;
    let light_max = src.pick("light_max_gb", None, d.light.max.min(max), parse_size, size)?;
    let light_reserve = src.pick("light_reserve_gb", None, d.light.reserve, parse_size, size)?;
    let light = Limits {
        max: light_max,
        start: floor.saturating_add(light_reserve),
        reserve: light_reserve,
    };
    let gpu = src.pick("gpu", o.gpu, false, parse_bool, plain)?;
    let (class, class_why) = match class {
        Some(Class::Heavy) => {
            let why = match src.source("class") {
                Some(Source::Flag) => "of --heavy".to_string(),
                Some(s) => format!("of `class = heavy` ({s})"),
                None => String::new(),
            };
            (Class::Heavy, why)
        }
        Some(Class::Light) => (Class::Light, String::new()),
        None if gpu => (Class::Heavy, "it uses the GPU".to_string()),
        None if src.chosen("max_gb") && max > light_max => (
            Class::Heavy,
            format!(
                "its max_gb of {} is over the light limit of {}",
                fmt_size(max),
                fmt_size(light_max)
            ),
        ),
        None => (Class::Light, String::new()),
    };
    // A light job has the light limits, except those chosen for this job.
    let mine = match class {
        Class::Heavy => heavy,
        Class::Light => {
            let reserve = if src.chosen("reserve_gb") {
                reserve
            } else if src.chosen("start_gb") {
                light_reserve.min(start)
            } else {
                light_reserve
            };
            Limits {
                max: if src.chosen("max_gb") { max } else { light_max },
                start: if src.chosen("start_gb") {
                    start
                } else {
                    floor.saturating_add(reserve)
                },
                reserve,
            }
        }
    };
    let ramp = src.pick(
        "ramp_secs",
        o.ramp_secs,
        d.ramp.as_secs_f64(),
        parse_secs,
        secs_shown,
    )?;
    let grace = src.pick(
        "grace_secs",
        o.grace_secs,
        d.grace.as_secs_f64(),
        parse_secs,
        secs_shown,
    )?;
    let jobs = src.pick("jobs", o.jobs, default_jobs(m, class), parse_count, plain)?;
    let test_threads = src.pick(
        "test_threads",
        o.test_threads,
        d.test_threads,
        parse_count,
        plain,
    )?;
    let env_defaults = src.pick("env", o.env, true, parse_bool, plain)?;
    let retry = src.pick("retry", o.retry, 0, parse_retry, plain)?;
    let gpu_slots = src.pick("gpu_slots", o.gpu_slots, d.gpu_slots, parse_count, plain)?;
    let max_secs = src.pick("max_secs", o.max_secs, 0.0, parse_secs, secs_or_none)?;
    let hang_gate = src.pick("hang_gate", o.hang_gate, d.hang_gate, parse_bool, plain)?;
    let stall = src.pick(
        "stall_secs",
        o.stall_secs,
        d.stall.as_secs_f64(),
        parse_secs,
        secs_or_off,
    )?;
    let gpu_leak_count = src.pick(
        "gpu_leak_count",
        o.gpu_leak_count,
        d.gpu_leak_count as usize,
        parse_count,
        plain,
    )?;
    let gpu_growth = src.pick(
        "gpu_growth_gb",
        o.gpu_growth,
        d.gpu_growth,
        parse_size,
        size_or_off,
    )?;
    let growth_secs = src.pick(
        "gpu_growth_secs",
        o.gpu_growth_secs,
        d.gpu_growth_window.as_secs_f64(),
        parse_secs,
        secs_shown,
    )?;

    let poll_ms = match env("MEMGATE_POLL_MS") {
        Some(v) => v
            .trim()
            .parse::<u64>()
            .map_err(|_| format!("MEMGATE_POLL_MS: `{v}` is not a number"))?
            .max(10),
        None => d.poll.as_millis() as u64,
    };
    let settle = match env("MEMGATE_SETTLE_MS") {
        Some(v) => Duration::from_millis(
            v.trim()
                .parse::<u64>()
                .map_err(|_| format!("MEMGATE_SETTLE_MS: `{v}` is not a number"))?,
        ),
        None => Duration::from_millis(poll_ms * 3),
    };
    Ok(Resolved {
        settings: Settings {
            class,
            class_why,
            light,
            heavy,
            heavy_slots,
            max: mine.max,
            floor,
            start: mine.start,
            reserve: mine.reserve,
            slots,
            ramp: Duration::from_secs_f64(ramp),
            grace: Duration::from_secs_f64(grace),
            poll: Duration::from_millis(poll_ms),
            settle,
            jobs,
            test_threads,
            env_defaults,
            retry,
            gpu,
            gpu_slots,
            max_secs: (max_secs > 0.0).then(|| Duration::from_secs_f64(max_secs)),
            hang_gate,
            stall: Duration::from_secs_f64(stall),
            gpu_leak_count: gpu_leak_count as u64,
            gpu_growth,
            // A window under a tick of the poll loop could never see growth.
            gpu_growth_window: Duration::from_secs_f64(growth_secs.max(0.5)),
            jobs_forced: o.jobs.is_some(),
            test_threads_forced: o.test_threads.is_some(),
        },
        profile: profile.map(String::from),
        sources: src.seen,
    })
}

/// Places the config file is looked for, in order. The first is where
/// `memgate config init` writes when none exists: on macOS
/// `~/Library/Application Support/memgate/config.toml`, elsewhere
/// `~/.config/memgate/config.toml`; `$XDG_CONFIG_HOME/memgate/config.toml`
/// comes first when that variable is set, and `~/.config/memgate` is
/// accepted on macOS too.
pub fn candidates() -> Vec<PathBuf> {
    let var = |k: &str| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    let mut out = Vec::new();
    if let Some(x) = var("XDG_CONFIG_HOME") {
        out.push(x.join("memgate/config.toml"));
    }
    if let Some(home) = var("HOME") {
        if cfg!(target_os = "macos") {
            out.push(home.join("Library/Application Support/memgate/config.toml"));
        }
        out.push(home.join(".config/memgate/config.toml"));
    }
    out.dedup();
    out
}

/// `$MEMGATE_CONFIG`, else the first candidate that exists, else the first
/// candidate (where a new file would go).
pub fn config_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("MEMGATE_CONFIG").filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(p));
    }
    let c = candidates();
    c.iter().find(|p| p.exists()).or(c.first()).cloned()
}

/// Reads and parses the config file, if there is one.
pub fn read_file() -> Result<(Option<PathBuf>, FileConfig), String> {
    let Some(path) = config_path() else {
        return Ok((None, FileConfig::default()));
    };
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            let cfg = parse_file(&text).map_err(|e| format!("{}: {e}", path.display()))?;
            Ok((Some(path), cfg))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Ok((Some(path), FileConfig::default()))
        }
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

pub fn machine() -> Machine {
    Machine {
        total: crate::sys::total_memory(),
        cpus: crate::sys::cpus(),
    }
}

/// Settings for this process: flags, the real environment, the config file.
/// `profile` is the `--profile` flag; `MEMGATE_PROFILE` is used if it is unset.
pub fn load(o: &Overrides, profile: Option<&str>) -> Result<Resolved, String> {
    let (path, file) = read_file()?;
    let env_profile = std::env::var("MEMGATE_PROFILE")
        .ok()
        .filter(|p| !p.is_empty());
    let profile = profile.map(String::from).or(env_profile);
    resolve(
        o,
        &|k| std::env::var(k).ok(),
        &file,
        profile.as_deref(),
        machine(),
    )
    .map_err(|e| match (&path, e.starts_with("MEMGATE_")) {
        (Some(p), false) => format!("{}: {e}", p.display()),
        _ => e,
    })
}

/// Environment that keeps build tools and test runners from starting one
/// process per core. `--jobs` / `--test-threads` given on the command line
/// override inherited variables; values from the config file, a profile or
/// the defaults only fill in variables that are unset.
///
/// make is left alone: it is serial unless told otherwise, and MAKEFLAGS
/// would run makefiles in parallel that cannot take it.
pub fn tool_env(is_set: &dyn Fn(&str) -> bool, s: &Settings) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if !s.env_defaults {
        return out;
    }
    let mut put = |key: &str, value: String, forced: bool| {
        if forced || !is_set(key) {
            out.push((key.to_string(), value));
        }
    };
    for key in [
        "CARGO_BUILD_JOBS",
        "CMAKE_BUILD_PARALLEL_LEVEL",
        "GOMAXPROCS",
    ] {
        put(key, s.jobs.to_string(), s.jobs_forced);
    }
    // nextest ignores RUST_TEST_THREADS (its default is one thread per core).
    for key in [
        "RUST_TEST_THREADS",
        "NEXTEST_TEST_THREADS",
        "VITEST_MAX_WORKERS",
        "PYTEST_XDIST_AUTO_NUM_WORKERS",
    ] {
        put(key, s.test_threads.to_string(), s.test_threads_forced);
    }
    // Incremental artifacts cost memory and disk and rarely help a guarded build.
    put("CARGO_INCREMENTAL", "0".to_string(), false);
    out
}

/// A size in GB as a config value: `9`, `2.4`.
fn gb_value(bytes: u64) -> String {
    let s = format!("{:.1}", bytes as f64 / GIB as f64);
    s.strip_suffix(".0").map(String::from).unwrap_or(s)
}

/// The commented file `memgate config init` writes, with this machine's defaults.
pub fn default_file(m: Machine) -> String {
    let d = Settings::defaults(m);
    let values: BTreeMap<&str, String> = [
        ("class", "\"auto\"".to_string()),
        ("light_max_gb", gb_value(d.light.max)),
        ("light_reserve_gb", gb_value(d.light.reserve)),
        ("max_gb", gb_value(d.heavy.max)),
        ("floor_gb", gb_value(d.floor)),
        ("start_gb", gb_value(d.heavy.start)),
        ("reserve_gb", gb_value(d.heavy.reserve)),
        ("slots", d.slots.to_string()),
        ("heavy_slots", d.heavy_slots.to_string()),
        ("ramp_secs", d.ramp.as_secs().to_string()),
        ("grace_secs", d.grace.as_secs().to_string()),
        ("jobs", d.jobs.to_string()),
        ("test_threads", d.test_threads.to_string()),
        ("env", "true".to_string()),
        ("retry", "0".to_string()),
        ("gpu", "false".to_string()),
        ("gpu_slots", d.gpu_slots.to_string()),
        ("max_secs", "0".to_string()),
        ("hang_gate", d.hang_gate.to_string()),
        ("stall_secs", d.stall.as_secs().to_string()),
        ("gpu_leak_count", d.gpu_leak_count.to_string()),
        ("gpu_growth_gb", gb_value(d.gpu_growth)),
        ("gpu_growth_secs", d.gpu_growth_window.as_secs().to_string()),
    ]
    .into_iter()
    .collect();
    let mut out = format!(
        "# memgate configuration. Uncomment a line to change a setting.\n\
         #\n\
         # Precedence: command-line flags > MEMGATE_* environment variables\n\
         #   > the selected [profile.NAME] > the settings at the top of this file > defaults.\n\
         # Sizes are in GB; a string may give a unit instead: 2.5, \"512M\", \"12G\".\n\
         # The values shown are the defaults for this machine ({} RAM, {} CPUs).\n\
         # Check the file with `memgate config check`.\n",
        fmt_size(m.total),
        m.cpus
    );
    for (key, help) in KEYS {
        out.push_str(&format!("\n# {help}\n# {key} = {}\n", values[key]));
    }
    out.push_str(
        "\n# Profiles override the settings above; pick one with\n\
         # `memgate run --profile release -- cargo build --release` or MEMGATE_PROFILE.\n\
         #\n\
         # [profile.release]\n\
         # class = \"heavy\"\n\
         # jobs = 2\n",
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAC24: Machine = Machine {
        total: 24 * GIB,
        cpus: 10,
    };

    fn no_env(_: &str) -> Option<String> {
        None
    }

    fn file(text: &str) -> FileConfig {
        parse_file(text).unwrap()
    }

    #[test]
    fn defaults_scale_with_ram() {
        let d = Settings::defaults(MAC24);
        assert_eq!(d.class, Class::Light);
        assert_eq!((d.max, d.reserve), (4 * GIB, 2 * GIB));
        assert_eq!(d.start, d.floor + 2 * GIB);
        assert_eq!(
            d.heavy,
            Limits {
                max: 12 * GIB,
                start: 6 * GIB,
                reserve: 6 * GIB
            }
        );
        assert!(d.floor > 2 * GIB && d.floor < 3 * GIB);
        assert_eq!((d.slots, d.heavy_slots), (4, 1));
        assert_eq!(d.jobs, 4);
        assert_eq!(d.test_threads, 4);
        assert!(d.env_defaults);

        let small = Settings::defaults(Machine {
            total: 8 * GIB,
            cpus: 4,
        });
        assert_eq!(small.slots, 1);
        assert_eq!(small.jobs, 1);
        assert_eq!(small.max, 4 * GIB);
        assert_eq!(small.floor, GIB);

        let big = Settings::defaults(Machine {
            total: 128 * GIB,
            cpus: 16,
        });
        assert_eq!(big.slots, 8, "two cores each");
        assert_eq!(big.jobs, 16, "capped at the CPU count");
    }

    #[test]
    fn precedence_flag_env_profile_file_default() {
        let f = file(
            "max_gb = 5\nslots = 3\nfloor_gb = \"1G\"\njobs = 4\n\
             [profile.release]\nmax_gb = 12\njobs = 2\nretry = 1\n",
        );
        let env = |k: &str| match k {
            "MEMGATE_MAX_GB" => Some("7".to_string()),
            "MEMGATE_START_GB" => Some("512M".to_string()),
            _ => None,
        };
        let flags = Overrides {
            max: Some(11 * GIB),
            ..Default::default()
        };
        let r = resolve(&flags, &env, &f, Some("release"), MAC24).unwrap();
        let s = &r.settings;
        assert_eq!(s.max, 11 * GIB, "flag beats env");
        assert_eq!(r.source("max_gb"), Some(&Source::Flag));
        assert_eq!(s.start, 512 << 20, "env beats default");
        assert_eq!(
            r.source("start_gb"),
            Some(&Source::Env("MEMGATE_START_GB".into()))
        );
        assert_eq!(s.reserve, 512 << 20, "reserve follows start");
        assert_eq!(s.jobs, 2, "profile beats file");
        assert_eq!(r.source("jobs"), Some(&Source::Profile("release".into())));
        assert_eq!(s.retry, 1);
        assert_eq!(s.slots, 3, "file beats default");
        assert_eq!(r.source("slots"), Some(&Source::File));
        assert_eq!(s.floor, GIB);
        assert_eq!(s.test_threads, 4);
        assert_eq!(r.source("test_threads"), Some(&Source::Default));
        assert_eq!(r.sources.len(), KEYS.len(), "every key is reported");

        let r = resolve(&Overrides::default(), &env, &f, Some("release"), MAC24).unwrap();
        assert_eq!(r.settings.max, 7 * GIB, "env beats profile");

        let r = resolve(&Overrides::default(), &no_env, &f, Some("release"), MAC24).unwrap();
        assert_eq!(r.settings.max, 12 * GIB, "profile beats file");

        let r = resolve(&Overrides::default(), &no_env, &f, None, MAC24).unwrap();
        assert_eq!(r.settings.heavy.max, 5 * GIB, "file beats default");
        assert_eq!(r.settings.max, 4 * GIB, "it is for heavy jobs");
        assert_eq!(r.settings.jobs, 4);
    }

    #[test]
    fn unknown_profiles_and_keys_are_errors() {
        let f = file("[profile.release]\njobs = 2\n");
        let err = resolve(&Overrides::default(), &no_env, &f, Some("fast"), MAC24).unwrap_err();
        assert!(
            err.contains("unknown profile `fast`") && err.contains("release"),
            "{err}"
        );
        let err = resolve(
            &Overrides::default(),
            &no_env,
            &FileConfig::default(),
            Some("x"),
            MAC24,
        )
        .unwrap_err();
        assert!(err.contains("defines no profiles"), "{err}");

        let err = parse_file("max_gb = 5\nmax_gbb = 6\n").unwrap_err();
        assert_eq!(err, "unknown key `max_gbb`");
        let err = parse_file("[profile.release]\njobz = 2\n").unwrap_err();
        assert_eq!(err, "unknown key `jobz` in [profile.release]");
        let err = parse_file("[other]\nx = 1\n").unwrap_err();
        assert!(err.contains("unknown key `other`"), "{err}");
        let err = parse_file("slots = [1, 2]\n").unwrap_err();
        assert!(err.contains("`slots` must be"), "{err}");
        let err = parse_file("slots = \n").unwrap_err();
        assert!(err.starts_with("line 1:"), "{err}");
        assert!(!err.contains('\n'), "one line: {err}");
    }

    #[test]
    fn bad_values_name_their_source() {
        let env = |k: &str| (k == "MEMGATE_SLOTS").then(|| "0".to_string());
        let err = resolve(
            &Overrides::default(),
            &env,
            &FileConfig::default(),
            None,
            MAC24,
        )
        .unwrap_err();
        assert!(err.contains("MEMGATE_SLOTS"), "{err}");
        let err = resolve(
            &Overrides::default(),
            &no_env,
            &file("max_gb = \"huge\""),
            None,
            MAC24,
        )
        .unwrap_err();
        assert!(err.contains("`max_gb`"), "{err}");
        let f = file("[profile.p]\nenv = \"maybe\"\n");
        let err = resolve(&Overrides::default(), &no_env, &f, Some("p"), MAC24).unwrap_err();
        assert!(err.contains("[profile.p] `env`"), "{err}");
    }

    #[test]
    fn value_types() {
        let f =
            file("max_gb = 2.5\nfloor_gb = \"512M\"\nenv = false\nretry = 2\ngrace_secs = 0.5\n");
        let r = resolve(&Overrides::default(), &no_env, &f, None, MAC24).unwrap();
        assert_eq!(r.settings.max, 5 * GIB / 2);
        assert_eq!(r.settings.floor, 512 << 20);
        assert!(!r.settings.env_defaults);
        assert_eq!(r.settings.retry, 2);
        assert_eq!(r.settings.grace, Duration::from_millis(500));
        let env = |k: &str| (k == "MEMGATE_ENV").then(|| "on".to_string());
        let r = resolve(&Overrides::default(), &env, &f, None, MAC24).unwrap();
        assert!(r.settings.env_defaults);
    }

    #[test]
    fn legacy_variables_come_after_memgate_ones() {
        let env = |k: &str| match k {
            "MEMGUARD_MAX_GB" => Some("12".to_string()),
            "MEMGUARD_SLOTS" => Some("1".to_string()),
            "MEMGATE_SLOTS" => Some("3".to_string()),
            "MEMGUARD_JOBS" => Some("1".to_string()),
            _ => None,
        };
        let f = file("max_gb = 5\n");
        let r = resolve(&Overrides::default(), &env, &f, None, MAC24).unwrap();
        assert_eq!(r.settings.max, 12 * GIB, "legacy env beats the file");
        assert_eq!(
            r.source("max_gb"),
            Some(&Source::Env("MEMGUARD_MAX_GB".into()))
        );
        assert_eq!(r.settings.slots, 3, "MEMGATE_ wins over the legacy name");
        assert_eq!(r.settings.jobs, 6, "only the four old names are read");
    }

    #[test]
    fn gpu_settings_default_off_and_come_from_every_source() {
        let r = resolve(
            &Overrides::default(),
            &no_env,
            &FileConfig::default(),
            None,
            MAC24,
        )
        .unwrap();
        assert!(!r.settings.gpu);
        assert_eq!(r.settings.gpu_slots, 1);
        assert_eq!(r.settings.max_secs, None);

        let f = file("gpu_slots = 2\n[profile.metal]\ngpu = true\nmax_secs = 600\n");
        let r = resolve(&Overrides::default(), &no_env, &f, Some("metal"), MAC24).unwrap();
        assert!(r.settings.gpu, "a profile can mark its jobs as GPU jobs");
        assert_eq!(r.settings.gpu_slots, 2);
        assert_eq!(r.settings.max_secs, Some(Duration::from_secs(600)));
        assert_eq!(r.source("gpu"), Some(&Source::Profile("metal".into())));

        let env = |k: &str| (k == "MEMGATE_GPU").then(|| "1".to_string());
        let r = resolve(
            &Overrides::default(),
            &env,
            &FileConfig::default(),
            None,
            MAC24,
        )
        .unwrap();
        assert!(r.settings.gpu, "MEMGATE_GPU=1");
        assert_eq!(r.source("gpu"), Some(&Source::Env("MEMGATE_GPU".into())));

        let flags = Overrides {
            gpu: Some(true),
            gpu_slots: Some(3),
            max_secs: Some(30.0),
            ..Default::default()
        };
        let r = resolve(&flags, &no_env, &FileConfig::default(), None, MAC24).unwrap();
        assert!(r.settings.gpu && r.settings.gpu_slots == 3);
        assert_eq!(r.settings.max_secs, Some(Duration::from_secs(30)));

        let f = file("max_secs = 0\n");
        let r = resolve(&Overrides::default(), &no_env, &f, None, MAC24).unwrap();
        assert_eq!(r.settings.max_secs, None, "0 means no limit");

        let f = file("gpu_slots = 0\n");
        let err = resolve(&Overrides::default(), &no_env, &f, None, MAC24).unwrap_err();
        assert!(err.contains("gpu_slots"), "{err}");
    }

    #[test]
    fn hang_gate_settings_default_and_come_from_every_source() {
        let r = resolve(
            &Overrides::default(),
            &no_env,
            &FileConfig::default(),
            None,
            MAC24,
        )
        .unwrap();
        let s = &r.settings;
        assert_eq!(
            s.hang_gate,
            cfg!(target_os = "macos"),
            "on by default on macOS"
        );
        assert_eq!(s.stall, Duration::from_secs(3));
        assert_eq!(s.gpu_leak_count, 400_000);
        assert_eq!(s.gpu_growth, 2 * GIB);
        assert_eq!(s.gpu_growth_window, Duration::from_secs(10));

        let f = file("hang_gate = false\nstall_secs = 0\n[profile.p]\ngpu_growth_gb = 4\ngpu_growth_secs = 20\n");
        let r = resolve(&Overrides::default(), &no_env, &f, Some("p"), MAC24).unwrap();
        assert!(!r.settings.hang_gate);
        assert!(r.settings.stall.is_zero(), "0 turns the stall detector off");
        assert_eq!(r.settings.gpu_growth, 4 * GIB);
        assert_eq!(r.settings.gpu_growth_window, Duration::from_secs(20));

        let env = |k: &str| (k == "MEMGATE_HANG_GATE").then(|| "1".to_string());
        let r = resolve(&Overrides::default(), &env, &f, None, MAC24).unwrap();
        assert!(r.settings.hang_gate, "the environment beats the file");

        let flags = Overrides {
            hang_gate: Some(false),
            stall_secs: Some(1.5),
            gpu_leak_count: Some(1000),
            gpu_growth: Some(GIB),
            gpu_growth_secs: Some(5.0),
            ..Default::default()
        };
        let r = resolve(&flags, &env, &f, None, MAC24).unwrap();
        assert!(!r.settings.hang_gate, "a flag beats the environment");
        assert_eq!(r.settings.stall, Duration::from_millis(1500));
        assert_eq!(r.settings.gpu_leak_count, 1000);
        assert_eq!(r.settings.gpu_growth, GIB);
        assert_eq!(r.source("hang_gate"), Some(&Source::Flag));

        let err = resolve(
            &Overrides::default(),
            &no_env,
            &file("gpu_leak_count = 0\n"),
            None,
            MAC24,
        )
        .unwrap_err();
        assert!(err.contains("gpu_leak_count"), "{err}");
    }

    #[test]
    fn few_cpus_still_leave_a_slot_for_light_jobs() {
        let slots = |gb, cpus| {
            Settings::defaults(Machine {
                total: gb * GIB,
                cpus,
            })
            .slots
        };
        assert_eq!((slots(64, 3), slots(64, 8), slots(24, 15)), (2, 4, 4));
        assert_eq!(slots(8, 8), 1, "too little memory for two");
    }

    #[test]
    fn jobs_are_light_unless_something_says_heavy() {
        let load = |o: Overrides, f: &str, profile| {
            resolve(&o, &no_env, &file(f), profile, MAC24)
                .unwrap()
                .settings
        };
        let max = |gb| Overrides {
            max: Some(gb * GIB),
            ..Default::default()
        };
        let class = |c| Overrides {
            class: Some(c),
            ..Default::default()
        };
        let plain = load(Overrides::default(), "", None);
        assert_eq!((plain.class, plain.max), (Class::Light, 4 * GIB));

        let s = load(class(Class::Heavy), "", None);
        assert_eq!((s.max, s.start, s.jobs), (12 * GIB, 6 * GIB, 6));
        assert_eq!(s.class_why, "of --heavy");
        let s = load(max(16), "", None);
        assert_eq!((s.class, s.max), (Class::Heavy, 16 * GIB));
        assert!(s.class_why.contains("16.00 GB is over"), "{}", s.class_why);
        let s = load(max(3), "", None);
        assert_eq!((s.class, s.max), (Class::Light, 3 * GIB));
        let mut o = max(6);
        o.class = Some(Class::Light);
        let s = load(o, "", None);
        assert_eq!(
            (s.class, s.max, s.reserve),
            (Class::Light, 6 * GIB, 2 * GIB)
        );
        let o = Overrides {
            gpu: Some(true),
            ..Default::default()
        };
        assert_eq!(load(o, "", None).class, Class::Heavy);

        // For every job in the file: no reason to call this one heavy.
        let s = load(Overrides::default(), "max_gb = 9\nlight_max_gb = 5", None);
        assert_eq!(
            (s.class, s.max, s.heavy.max),
            (Class::Light, 5 * GIB, 9 * GIB)
        );
        let f = "[profile.train]\nclass = \"heavy\"\n[profile.lto]\nmax_gb = 12\n";
        assert_eq!(
            load(Overrides::default(), f, Some("train")).class,
            Class::Heavy
        );
        assert_eq!(
            load(Overrides::default(), f, Some("lto")).class,
            Class::Heavy
        );

        let bad = file("class = \"big\"");
        let err = resolve(&Overrides::default(), &no_env, &bad, None, MAC24).unwrap_err();
        assert_eq!(err, "`class`: `big` is not light, heavy or auto");
    }

    #[test]
    fn hidden_timing_knobs() {
        let env = |k: &str| (k == "MEMGATE_POLL_MS").then(|| "50".to_string());
        let r = resolve(
            &Overrides::default(),
            &env,
            &FileConfig::default(),
            None,
            MAC24,
        )
        .unwrap();
        assert_eq!(r.settings.poll, Duration::from_millis(50));
        assert_eq!(r.settings.settle, Duration::from_millis(150));
    }

    #[test]
    fn default_file_is_valid_commented_or_not() {
        let text = default_file(MAC24);
        assert_eq!(
            parse_file(&text).unwrap(),
            FileConfig::default(),
            "all commented out"
        );
        let uncommented: String = text
            .lines()
            .map(|l| {
                let body = l.strip_prefix("# ").unwrap_or(l);
                if body.contains(" = ") || body.starts_with("[profile") {
                    body.to_string()
                } else {
                    l.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let f = parse_file(&uncommented).unwrap();
        assert_eq!(f.base.len(), KEYS.len());
        assert_eq!(f.base["max_gb"], "12");
        assert_eq!(f.base["light_max_gb"], "4");
        assert_eq!(f.profiles["release"]["class"], "heavy");
        let r = resolve(&Overrides::default(), &no_env, &f, None, MAC24).unwrap();
        assert_eq!(
            r.settings,
            resolve(
                &Overrides::default(),
                &no_env,
                &FileConfig::default(),
                None,
                MAC24
            )
            .unwrap()
            .settings
        );
    }

    #[test]
    fn tool_env_respects_existing_values() {
        let s = Settings::defaults(MAC24);
        let none_set = tool_env(&|_| false, &s);
        assert!(none_set.contains(&("CARGO_BUILD_JOBS".into(), "4".into())));
        assert!(none_set.contains(&("NEXTEST_TEST_THREADS".into(), "4".into())));
        assert!(none_set.contains(&("CARGO_INCREMENTAL".into(), "0".into())));

        assert!(tool_env(&|_| true, &s).is_empty());
        let only_jobs_set = tool_env(&|k| k == "CARGO_BUILD_JOBS", &s);
        assert!(!only_jobs_set.iter().any(|(k, _)| k == "CARGO_BUILD_JOBS"));
        assert_eq!(only_jobs_set.len(), 7);
        assert!(!none_set.iter().any(|(k, _)| k == "MAKEFLAGS"));

        // A command-line flag wins over an inherited value.
        let forced = Settings {
            jobs: 2,
            jobs_forced: true,
            ..s.clone()
        };
        let v = tool_env(&|_| true, &forced);
        let keys: Vec<&str> = v.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            keys,
            [
                "CARGO_BUILD_JOBS",
                "CMAKE_BUILD_PARALLEL_LEVEL",
                "GOMAXPROCS"
            ]
        );
        assert!(v.iter().all(|(_, n)| n == "2"));
        // A config value does not.
        let r = resolve(
            &Overrides::default(),
            &no_env,
            &file("jobs = 3\n"),
            None,
            MAC24,
        )
        .unwrap();
        assert!(tool_env(&|_| true, &r.settings).is_empty());
        let r = resolve(
            &Overrides {
                jobs: Some(3),
                ..Default::default()
            },
            &no_env,
            &FileConfig::default(),
            None,
            MAC24,
        )
        .unwrap();
        assert!(r.settings.jobs_forced && !r.settings.test_threads_forced);

        let off = Settings {
            env_defaults: false,
            ..s
        };
        assert!(tool_env(&|_| false, &off).is_empty());
    }
}
