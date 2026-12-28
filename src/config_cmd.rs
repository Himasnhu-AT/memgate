//! `memgate config init | show | path | check`.

use std::path::{Path, PathBuf};

use serde_json::json;

use crate::cli::{ConfigCmd, SettingsArgs};
use crate::config::{self, FileConfig, Overrides, Source};
use crate::ui::{self, Screen};
use crate::units::short_size;

pub fn main(cmd: ConfigCmd) -> i32 {
    match cmd {
        ConfigCmd::Init { force } => init(force),
        ConfigCmd::Show { settings, json } => show(&settings, json),
        ConfigCmd::Path => path(),
        ConfigCmd::Check { file } => check(file),
    }
}

fn require_path() -> Result<PathBuf, i32> {
    config::config_path().ok_or_else(|| {
        note!("memgate: cannot find a config directory; set MEMGATE_CONFIG");
        2
    })
}

fn init(force: bool) -> i32 {
    let path = match require_path() {
        Ok(p) => p,
        Err(code) => return code,
    };
    if path.exists() && !force {
        note!(
            "memgate: {} already exists; use --force to replace it",
            path.display()
        );
        return 1;
    }
    if let Some(dir) = path.parent() {
        if let Err(e) = std::fs::create_dir_all(dir) {
            note!("memgate: cannot create {}: {e}", dir.display());
            return 1;
        }
    }
    match std::fs::write(&path, config::default_file(config::machine())) {
        Ok(()) => {
            println!("{}", path.display());
            0
        }
        Err(e) => {
            note!("memgate: cannot write {}: {e}", path.display());
            1
        }
    }
}

fn path() -> i32 {
    let path = match require_path() {
        Ok(p) => p,
        Err(code) => return code,
    };
    println!("{}", path.display());
    if !path.exists() {
        note!("memgate: (no file yet; `memgate config init` creates one)");
    }
    0
}

fn show(args: &SettingsArgs, json: bool) -> i32 {
    let r = match config::load(&args.overrides(), args.profile.as_deref()) {
        Ok(r) => r,
        Err(e) => {
            note!("memgate: {e}");
            return 2;
        }
    };
    let path = config::config_path();
    let exists = path.as_deref().is_some_and(Path::exists);
    let shown_path = path
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    if json {
        let settings: serde_json::Map<String, serde_json::Value> = r
            .sources
            .iter()
            .map(|(k, v, s)| {
                (
                    k.to_string(),
                    json!({ "value": v, "source": s.to_string() }),
                )
            })
            .collect();
        let v = json!({
            "config_file": shown_path,
            "config_file_exists": exists,
            "profile": r.profile,
            "settings": settings,
        });
        println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
        return 0;
    }
    let scr = Screen::stdout();
    let kw = r.sources.iter().map(|(k, ..)| k.len()).max().unwrap_or(0);
    let vw = r.sources.iter().map(|(_, v, _)| v.len()).max().unwrap_or(0);
    let mut out = format!(
        "{} {shown_path}{}\n{} {}\n\n",
        scr.paint(ui::BOLD, "Config file"),
        if exists { "" } else { " (not found)" },
        scr.paint(ui::BOLD, "Profile    "),
        r.profile.as_deref().unwrap_or("(none)")
    );
    let s = &r.settings;
    out += &format!(
        "A job run like this is {}: it starts when {} is free and is killed at {}\n\n",
        s.class,
        short_size(s.start.max(s.floor).max(s.reserve)),
        short_size(s.max)
    );
    let head = format!("{:<kw$}  {:<vw$}  FROM", "SETTING", "VALUE");
    out += &scr.paint(ui::DIM, &head);
    out += "\n";
    for (key, value, source) in &r.sources {
        // What someone changed stands out from the defaults.
        let style = if *source == Source::Default {
            ui::DIM
        } else {
            ui::CYAN
        };
        let source = scr.paint(style, &source.to_string());
        out += &format!("{key:<kw$}  {value:<vw$}  {source}\n");
    }
    ui::print(&out);
    0
}

/// Validates a file: TOML syntax, known keys, and every value in the top
/// level and in each profile.
pub fn validate(text: &str) -> Result<FileConfig, String> {
    let file = config::parse_file(text)?;
    let none = |_: &str| None;
    let m = config::machine();
    config::resolve(&Overrides::default(), &none, &file, None, m)?;
    for name in file.profiles.keys() {
        config::resolve(&Overrides::default(), &none, &file, Some(name), m)?;
    }
    Ok(file)
}

fn check(file: Option<PathBuf>) -> i32 {
    let path = match file {
        Some(p) => p,
        None => match require_path() {
            Ok(p) => p,
            Err(code) => return code,
        },
    };
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            println!(
                "{}: no such file; memgate uses its defaults",
                path.display()
            );
            return 0;
        }
        Err(e) => {
            note!("memgate: cannot read {}: {e}", path.display());
            return 2;
        }
    };
    match validate(&text) {
        Ok(f) => {
            let n = f.profiles.len();
            println!(
                "{}: ok ({} setting(s), {n} profile(s))",
                path.display(),
                f.base.len()
            );
            0
        }
        Err(e) => {
            note!("memgate: {}: {e}", path.display());
            2
        }
    }
}
