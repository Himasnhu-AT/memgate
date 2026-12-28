//! Text output for people: colors, terminal width, and fitting text to it.
//! Output that is not going to a terminal gets neither colors nor cuts.

use std::io::{IsTerminal, Write};

pub const BOLD: &str = "1";
pub const DIM: &str = "2";
pub const RED: &str = "31";
pub const GREEN: &str = "32";
pub const YELLOW: &str = "33";
pub const CYAN: &str = "36";

#[derive(Debug, Clone, Copy)]
pub struct Screen {
    /// Output goes to a terminal: draw bars and shorten what doesn't fit.
    pub tty: bool,
    pub color: bool,
    /// Columns to fit lines into; `None` never cuts.
    pub width: Option<usize>,
}

impl Screen {
    pub fn stdout() -> Screen {
        let tty = std::io::stdout().is_terminal();
        let set = |k: &str| std::env::var_os(k).is_some_and(|v| !v.is_empty());
        let dumb = std::env::var_os("TERM").is_some_and(|t| t == "dumb");
        Screen {
            tty,
            color: tty && !dumb && !set("NO_COLOR"),
            width: tty.then(|| size().map_or(100, |(cols, _)| cols)),
        }
    }

    pub fn paint(&self, style: &str, text: &str) -> String {
        if self.color && !style.is_empty() && !text.is_empty() {
            format!("\x1b[{style}m{text}\x1b[0m")
        } else {
            text.to_string()
        }
    }
}

/// Columns and rows of the terminal on stdout.
pub fn size() -> Option<(usize, usize)> {
    // SAFETY: winsize is plain data that the ioctl fills in.
    let (r, size) = unsafe {
        let mut size: libc::winsize = std::mem::zeroed();
        (libc::ioctl(1, libc::TIOCGWINSZ, &mut size), size)
    };
    (r == 0 && size.ws_col > 0 && size.ws_row > 0)
        .then_some((size.ws_col as usize, size.ws_row as usize))
}

/// Prints to stdout, ignoring a reader that went away (`memgate status | head -1`).
pub fn print(text: &str) {
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(text.as_bytes()).and_then(|()| out.flush());
}

/// Newlines, tabs and escape characters would break the layout: one space for each run.
pub fn one_line(s: &str) -> String {
    s.split(char::is_control)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Cuts the end of `s` so it takes at most `room` characters.
pub fn fit(s: &str, room: usize) -> String {
    if s.chars().count() <= room {
        return s.to_string();
    }
    s.chars().take(room.saturating_sub(1)).collect::<String>() + "…"
}

/// Cuts the start of `s` so it takes at most `room` characters.
pub fn fit_tail(s: &str, room: usize) -> String {
    let n = s.chars().count();
    if n <= room {
        return s.to_string();
    }
    "…".to_string() + &s.chars().skip(n + 1 - room.max(1)).collect::<String>()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fitting() {
        assert_eq!(fit("cargo", 5), "cargo");
        assert_eq!(fit("cargo build", 6), "cargo…");
        assert_eq!(fit("héé→ x", 4), "héé…", "counts characters, not bytes");
        assert_eq!(fit_tail("a/long/path", 5), "…path");
        assert_eq!(fit_tail("path", 4), "path");
        assert_eq!(one_line("a\n\n\tb\x1b[31m"), "a b [31m");
    }

    #[test]
    fn paint_only_in_color() {
        let mut s = Screen {
            tty: true,
            color: false,
            width: None,
        };
        assert_eq!(s.paint(BOLD, "x"), "x");
        s.color = true;
        assert_eq!(s.paint(BOLD, "x"), "\x1b[1mx\x1b[0m");
        assert_eq!(s.paint("", "x"), "x");
    }
}
