//! Settings: command-line flags, then `MEMGATE_*` environment variables, then
//! the config file, then defaults derived from the machine's RAM and CPUs.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use crate::units::{parse_count, parse_secs, parse_size, GIB};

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
}

#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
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
    /// `--jobs` / `--test-threads` were given: override inherited variables.
    pub jobs_forced: bool,
    pub test_threads_forced: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct Machine {
    pub total: u64,
    pub cpus: usize,
}

/// Keys allowed in the config file; each also has a `MEMGATE_<KEY>` variable.
pub const FILE_KEYS: &[&str] = &[
    "max_gb",
    "floor_gb",
    "start_gb",
    "reserve_gb",
    "slots",
    "ramp_secs",
    "grace_secs",
    "jobs",
    "test_threads",
];

impl Settings {
    /// Defaults scaled to the machine. On a 24 GB Mac with 8+ cores this gives
    /// max 9 GB, floor 2.4 GB, start 6 GB, 2 slots, 6 build jobs, 4 test threads.
    pub fn defaults(m: Machine) -> Settings {
        let t = m.total as f64;
        let gb = t / GIB as f64;
        let cpus = m.cpus.max(1);
        let start = (t * 0.25) as u64;
        Settings {
            max: (t * 0.375) as u64,
            floor: ((t * 0.10) as u64).max(GIB.min(m.total / 4)),
            start,
            reserve: start,
            slots: ((gb / 12.0) as usize).max(1),
            ramp: Duration::from_secs(60),
            grace: Duration::from_secs(5),
            poll: Duration::from_secs(1),
            settle: Duration::from_secs(3),
            jobs: ((gb / 4.0) as usize).clamp(1, cpus),
            test_threads: ((gb / 6.0) as usize).clamp(1, cpus),
            jobs_forced: false,
            test_threads_forced: false,
        }
    }
}

/// Looks up an environment variable.
pub type Lookup<'a> = &'a dyn Fn(&str) -> Option<String>;

struct Sources<'a> {
    env: Lookup<'a>,
    file: &'a BTreeMap<String, String>,
}

impl Sources<'_> {
    /// The first of: the flag, `MEMGATE_<KEY>`, the file's `key`.
    fn pick<T>(
        &self,
        flag: Option<T>,
        key: &str,
        parse: impl Fn(&str) -> Result<T, String>,
    ) -> Result<Option<T>, String> {
        if flag.is_some() {
            return Ok(flag);
        }
        let var = format!("MEMGATE_{}", key.to_ascii_uppercase());
        if let Some(v) = (self.env)(&var).filter(|v| !v.trim().is_empty()) {
            return parse(&v).map(Some).map_err(|e| format!("{var}: {e}"));
        }
        if let Some(v) = self.file.get(key) {
            return parse(v)
                .map(Some)
                .map_err(|e| format!("config file, `{key}`: {e}"));
        }
        Ok(None)
    }
}

fn secs(n: f64) -> Duration {
    Duration::from_secs_f64(n)
}

/// Merges flags, environment, config file and defaults (in that order).
pub fn resolve(
    o: &Overrides,
    env: Lookup,
    file: &BTreeMap<String, String>,
    m: Machine,
) -> Result<Settings, String> {
    let d = Settings::defaults(m);
    let src = Sources { env, file };
    let start = src
        .pick(o.start, "start_gb", parse_size)?
        .unwrap_or(d.start);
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
    Ok(Settings {
        max: src.pick(o.max, "max_gb", parse_size)?.unwrap_or(d.max),
        floor: src
            .pick(o.floor, "floor_gb", parse_size)?
            .unwrap_or(d.floor),
        start,
        // A job claims what it asked to have free unless told otherwise.
        reserve: src
            .pick(o.reserve, "reserve_gb", parse_size)?
            .unwrap_or(start),
        slots: src.pick(o.slots, "slots", parse_count)?.unwrap_or(d.slots),
        ramp: src
            .pick(o.ramp_secs, "ramp_secs", parse_secs)?
            .map_or(d.ramp, secs),
        grace: src
            .pick(o.grace_secs, "grace_secs", parse_secs)?
            .map_or(d.grace, secs),
        poll: Duration::from_millis(poll_ms),
        settle,
        jobs: src.pick(o.jobs, "jobs", parse_count)?.unwrap_or(d.jobs),
        test_threads: src
            .pick(o.test_threads, "test_threads", parse_count)?
            .unwrap_or(d.test_threads),
        jobs_forced: o.jobs.is_some(),
        test_threads_forced: o.test_threads.is_some(),
    })
}

/// Parses the config file: flat `key = value` lines (a subset of TOML), `#`
/// comments. Returns the values and warnings for lines it ignored.
pub fn parse_file(text: &str) -> (BTreeMap<String, String>, Vec<String>) {
    let mut map = BTreeMap::new();
    let mut warnings = Vec::new();
    for (i, raw) in text.lines().enumerate() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            warnings.push(format!("line {}: expected `key = value`", i + 1));
            continue;
        };
        let key = k.trim().to_string();
        if !FILE_KEYS.contains(&key.as_str()) {
            warnings.push(format!("line {}: unknown key `{key}`", i + 1));
            continue;
        }
        let value = v.trim().trim_matches('"').trim_matches('\'').to_string();
        map.insert(key, value);
    }
    (map, warnings)
}

/// `$MEMGATE_CONFIG`, else `$XDG_CONFIG_HOME/memgate/config.toml`, else
/// `~/.config/memgate/config.toml` (on macOS too, like most CLI tools).
pub fn config_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("MEMGATE_CONFIG").filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(p));
    }
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("memgate").join("config.toml"))
}

/// Settings for this process, from the real environment and config file.
pub fn load(o: &Overrides, quiet: bool) -> Result<Settings, String> {
    let mut file = BTreeMap::new();
    if let Some(path) = config_path() {
        if let Ok(text) = std::fs::read_to_string(&path) {
            let (map, warnings) = parse_file(&text);
            if !quiet {
                for w in warnings {
                    eprintln!("memgate: {}: {w}", path.display());
                }
            }
            file = map;
        }
    }
    let machine = Machine {
        total: crate::sys::total_memory(),
        cpus: crate::sys::cpus(),
    };
    resolve(o, &|k| std::env::var(k).ok(), &file, machine)
}

/// Environment defaults for cargo and test runners. Variables already set are
/// left alone unless the matching flag was given explicitly.
pub fn cargo_env(is_set: &dyn Fn(&str) -> bool, s: &Settings) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut put = |key: &str, value: String, force: bool| {
        if force || !is_set(key) {
            out.push((key.to_string(), value));
        }
    };
    put("CARGO_BUILD_JOBS", s.jobs.to_string(), s.jobs_forced);
    let tt = s.test_threads.to_string();
    put("RUST_TEST_THREADS", tt.clone(), s.test_threads_forced);
    // nextest ignores RUST_TEST_THREADS (its default is one thread per core).
    put("NEXTEST_TEST_THREADS", tt, s.test_threads_forced);
    // Incremental artifacts cost memory and disk and rarely help a guarded build.
    put("CARGO_INCREMENTAL", "0".to_string(), false);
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

    #[test]
    fn defaults_scale_with_ram() {
        let d = Settings::defaults(MAC24);
        assert_eq!(d.max, 9 * GIB);
        assert_eq!(d.start, 6 * GIB);
        assert_eq!(d.reserve, 6 * GIB);
        assert!(d.floor > 2 * GIB && d.floor < 3 * GIB);
        assert_eq!(d.slots, 2);
        assert_eq!(d.jobs, 6);
        assert_eq!(d.test_threads, 4);

        let small = Settings::defaults(Machine {
            total: 8 * GIB,
            cpus: 4,
        });
        assert_eq!(small.slots, 1);
        assert_eq!(small.jobs, 2);
        assert_eq!(small.floor, GIB);

        let big = Settings::defaults(Machine {
            total: 128 * GIB,
            cpus: 16,
        });
        assert_eq!(big.slots, 10);
        assert_eq!(big.jobs, 16, "capped at the CPU count");
    }

    #[test]
    fn precedence_flag_env_file_default() {
        let file = parse_file("max_gb = 5\nslots = 3\nfloor_gb = \"1G\"\n").0;
        let env = |k: &str| match k {
            "MEMGATE_MAX_GB" => Some("7".to_string()),
            "MEMGATE_START_GB" => Some("512M".to_string()),
            _ => None,
        };
        let flags = Overrides {
            max: Some(11 * GIB),
            ..Default::default()
        };
        let s = resolve(&flags, &env, &file, MAC24).unwrap();
        assert_eq!(s.max, 11 * GIB, "flag beats env and file");
        assert_eq!(s.start, 512 << 20, "env beats default");
        assert_eq!(s.reserve, 512 << 20, "reserve follows start");
        assert_eq!(s.slots, 3, "file beats default");
        assert_eq!(s.floor, GIB);
        assert_eq!(s.jobs, 6, "default");

        let s = resolve(&Overrides::default(), &env, &file, MAC24).unwrap();
        assert_eq!(s.max, 7 * GIB, "env beats file");

        let s = resolve(&Overrides::default(), &no_env, &file, MAC24).unwrap();
        assert_eq!(s.max, 5 * GIB, "file beats default");
    }

    #[test]
    fn bad_values_name_their_source() {
        let env = |k: &str| (k == "MEMGATE_SLOTS").then(|| "0".to_string());
        let err = resolve(&Overrides::default(), &env, &BTreeMap::new(), MAC24).unwrap_err();
        assert!(err.contains("MEMGATE_SLOTS"), "{err}");
        let file = parse_file("max_gb = huge").0;
        let err = resolve(&Overrides::default(), &no_env, &file, MAC24).unwrap_err();
        assert!(err.contains("config file"), "{err}");
    }

    #[test]
    fn hidden_timing_knobs() {
        let env = |k: &str| (k == "MEMGATE_POLL_MS").then(|| "50".to_string());
        let s = resolve(&Overrides::default(), &env, &BTreeMap::new(), MAC24).unwrap();
        assert_eq!(s.poll, Duration::from_millis(50));
        assert_eq!(s.settle, Duration::from_millis(150));
    }

    #[test]
    fn config_file_parsing() {
        let (map, warnings) = parse_file(
            "# memgate\nmax_gb = 12   # fat LTO\n\n[section]\nnope = 1\njobs=2\ngarbage\n",
        );
        assert_eq!(map.get("max_gb").map(String::as_str), Some("12"));
        assert_eq!(map.get("jobs").map(String::as_str), Some("2"));
        assert_eq!(map.len(), 2);
        assert_eq!(warnings.len(), 3, "{warnings:?}");
    }

    #[test]
    fn cargo_env_respects_existing_values() {
        let s = Settings::defaults(MAC24);
        let none_set = cargo_env(&|_| false, &s);
        assert!(none_set.contains(&("CARGO_BUILD_JOBS".into(), "6".into())));
        assert!(none_set.contains(&("NEXTEST_TEST_THREADS".into(), "4".into())));
        assert!(none_set.contains(&("CARGO_INCREMENTAL".into(), "0".into())));

        let all_set = cargo_env(&|_| true, &s);
        assert!(all_set.is_empty());

        let forced = Settings {
            jobs: 2,
            jobs_forced: true,
            ..s
        };
        let v = cargo_env(&|_| true, &forced);
        assert_eq!(v, vec![("CARGO_BUILD_JOBS".to_string(), "2".to_string())]);
    }
}
