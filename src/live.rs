//! The live view behind `memgate status` in a terminal: the status report,
//! redrawn until the user quits, and the log of a chosen job.
//!
//! memgate does not capture what jobs print. A job whose output goes to a file
//! has a log already; the view asks the system which file that is and reads
//! its end.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::config::Settings;
use crate::ledger::{Entry, Ledger, State, Store};
use crate::status::{self, Sample, View};
use crate::sys::{self, Output, Proc};
use crate::ui::{self, Screen};
use crate::units::{fmt_dur, fmt_size, short_size};
use crate::{signals, tree};

/// How much of the end of a log is read.
const TAIL: u64 = 256 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Key {
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
    Enter,
    Back,
    Tab,
    Quit,
}

/// The keys in what one read from the terminal returned.
fn keys(mut b: &[u8]) -> Vec<Key> {
    let mut out = Vec::new();
    while let Some((&c, rest)) = b.split_first() {
        b = rest;
        out.push(match c {
            b'q' | 3 => Key::Quit, // 3 is Ctrl-C
            b'k' => Key::Up,
            b'j' => Key::Down,
            b'b' => Key::PageUp,
            b' ' => Key::PageDown,
            b'g' => Key::Home,
            b'G' => Key::End,
            b'\r' | b'\n' | b'l' => Key::Enter,
            b'\t' => Key::Tab,
            8 | 127 => Key::Back,
            0x1b if matches!(b.first(), Some(b'[' | b'O')) => {
                let Some(n) = b[1..].iter().position(|c| (0x40..=0x7e).contains(c)) else {
                    break;
                };
                let seq = &b[1..n + 2];
                b = &b[n + 2..];
                match seq {
                    b"A" => Key::Up,
                    b"B" => Key::Down,
                    b"5~" => Key::PageUp,
                    b"6~" => Key::PageDown,
                    b"H" | b"1~" => Key::Home,
                    b"F" | b"4~" => Key::End,
                    _ => continue,
                }
            }
            0x1b => Key::Back,
            _ => continue,
        });
    }
    out
}

/// The terminal while the live view has it: the alternate screen, no cursor,
/// no line wrap, and keys delivered as they are typed. Dropping it puts
/// everything back.
struct Terminal {
    before: libc::termios,
}

extern "C" fn resized(_: libc::c_int) {}

impl Terminal {
    fn enter() -> io::Result<Terminal> {
        // SAFETY: termios and sigaction are plain data; fd 0 is a terminal
        // (checked by the caller) and the handler does nothing.
        let before = unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(0, &mut t) != 0 {
                return Err(io::Error::last_os_error());
            }
            let before = t;
            // Ctrl-C and Ctrl-Z arrive as keys, so neither can leave the
            // terminal in this state.
            t.c_lflag &= !(libc::ICANON | libc::ECHO | libc::ISIG | libc::IEXTEN);
            t.c_cc[libc::VMIN] = 1;
            t.c_cc[libc::VTIME] = 0;
            if libc::tcsetattr(0, libc::TCSANOW, &t) != 0 {
                return Err(io::Error::last_os_error());
            }
            // A handler, even an empty one, makes a resize end the wait for keys.
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = resized as extern "C" fn(libc::c_int) as libc::sighandler_t;
            libc::sigemptyset(&mut sa.sa_mask);
            libc::sigaction(libc::SIGWINCH, &sa, std::ptr::null_mut());
            before
        };
        ui::print("\x1b[?1049h\x1b[?25l\x1b[?7l");
        Ok(Terminal { before })
    }

    /// What was typed within `wait`: empty if nothing was (or the window was
    /// resized), `None` once the terminal is gone.
    fn read(&self, wait: Duration) -> Option<Vec<u8>> {
        // SAFETY: select and read get valid pointers and lengths for fd 0.
        unsafe {
            let mut set: libc::fd_set = std::mem::zeroed();
            libc::FD_SET(0, &mut set);
            let mut tv = libc::timeval {
                tv_sec: wait.as_secs() as libc::time_t,
                tv_usec: wait.subsec_micros() as libc::suseconds_t,
            };
            let none = std::ptr::null_mut();
            if libc::select(1, &mut set, none, none, &mut tv) <= 0 {
                return Some(Vec::new());
            }
            let mut buf = [0u8; 256];
            let n = libc::read(0, buf.as_mut_ptr().cast(), buf.len());
            (n > 0).then(|| buf[..n as usize].to_vec())
        }
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        ui::print("\x1b[?7h\x1b[?25h\x1b[?1049l");
        // SAFETY: restores the settings read in `enter`.
        unsafe {
            libc::tcsetattr(0, libc::TCSANOW, &self.before);
        }
    }
}

/// Repaints the screen in place, which does not flicker as clearing it would.
fn draw(lines: &[String]) {
    let mut out = String::from("\x1b[H");
    for (i, line) in lines.iter().enumerate() {
        if i > 0 {
            out += "\r\n";
        }
        out += line;
        out += "\x1b[K";
    }
    ui::print(&(out + "\x1b[J"));
}

/// One line of a log as a terminal would leave it: only what follows the last
/// carriage return (progress bars), without colors and control characters.
fn clean(line: &str) -> String {
    let line = line.trim_end_matches('\r');
    let line = line.rsplit('\r').next().unwrap_or(line);
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => match chars.next() {
                Some('[') => {
                    chars.find(|c| ('\x40'..='\x7e').contains(c));
                }
                // A title or a link: ends with BEL or ESC \.
                Some(']') => {
                    while let Some(c) = chars.next() {
                        if c == '\x07' || (c == '\x1b' && chars.next_if_eq(&'\\').is_some()) {
                            break;
                        }
                    }
                }
                _ => {}
            },
            '\t' => out += "    ",
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// The last lines of a file, from at most its last `max` bytes.
fn read_tail(path: &Path, max: u64) -> io::Result<Vec<String>> {
    let mut f = File::open(path)?;
    let skip = f.metadata()?.len().saturating_sub(max);
    f.seek(SeekFrom::Start(skip))?;
    let mut bytes = Vec::new();
    f.take(max).read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes);
    let mut lines: Vec<String> = text.lines().map(clean).collect();
    if skip > 0 && lines.len() > 1 {
        lines.remove(0); // most likely starts mid-line
    }
    Ok(lines)
}

fn wrap(line: &str, width: usize) -> Vec<String> {
    let chars: Vec<char> = line.chars().collect();
    if chars.is_empty() {
        return vec![String::new()];
    }
    chars
        .chunks(width.max(1))
        .map(|c| c.iter().collect())
        .collect()
}

/// The files a job writes its output to: its own first, then those of
/// commands inside it that were redirected. `Err` says why there are none.
fn logs(leader: i32, procs: &[Proc]) -> Result<Vec<PathBuf>, &'static str> {
    let mut pids: Vec<i32> = tree::members(procs, leader).iter().map(|p| p.pid).collect();
    pids.sort_by_key(|&p| (p != leader, p));
    let mut files = Vec::new();
    for pid in pids {
        for fd in [1, 2] {
            if let Output::File(path) = sys::output(pid, fd) {
                if !files.contains(&path) {
                    files.push(path);
                }
            }
        }
    }
    if !files.is_empty() {
        return Ok(files);
    }
    Err(match sys::output(leader, 1) {
        Output::Terminal => "This job prints to the terminal it was started in; look there.",
        Output::Discarded => "This job's output is thrown away (/dev/null).",
        _ => {
            "This job's output goes through a pipe to another program, so there is no \
             file to show. To see it here, send it to a file: memgate -- CMD > FILE 2>&1"
        }
    })
}

/// The log of one job. It outlives the job, so its last lines stay readable.
struct Log {
    job: Entry,
    rss: u64,
    ended: bool,
    files: Vec<PathBuf>,
    /// The file shown.
    shown: usize,
    lines: Vec<String>,
    /// Shown instead of lines when there are none.
    note: String,
    /// Screen lines between the end of the log and the bottom of the window.
    /// The log is not re-read while this is not 0, so the text stays put.
    scroll: usize,
    /// Screen lines the log had, and how many fit, when last drawn.
    height: usize,
    page: usize,
}

impl Log {
    fn open(job: &Entry, sample: &Sample) -> Log {
        let mut log = Log {
            job: job.clone(),
            rss: 0,
            ended: false,
            files: Vec::new(),
            shown: 0,
            lines: Vec::new(),
            note: String::new(),
            scroll: 0,
            height: 0,
            page: 1,
        };
        log.refresh(sample);
        log
    }

    fn refresh(&mut self, sample: &Sample) {
        let Some(job) = sample.ledger.get(self.job.id) else {
            self.ended = true;
            return self.read();
        };
        self.job = job.clone();
        self.rss = status::live_rss(job, &sample.procs);
        match job.child_pid.filter(|_| job.state != State::Waiting) {
            None => {
                self.files.clear();
                self.note = "This job is waiting; its log starts when it does.".into();
            }
            Some(pid) => match logs(pid, &sample.procs) {
                Ok(files) => {
                    // Commands inside the job come and go: stay on the same file.
                    let current = self.files.get(self.shown);
                    self.shown = files
                        .iter()
                        .position(|f| Some(f) == current)
                        .unwrap_or_default();
                    self.files = files;
                }
                // Keep a file found earlier: the job may just be exiting.
                Err(why) if self.files.is_empty() => self.note = why.into(),
                Err(_) => {}
            },
        }
        self.read();
    }

    fn read(&mut self) {
        if self.scroll > 0 {
            return;
        }
        let Some(path) = self.files.get(self.shown) else {
            self.lines.clear();
            return;
        };
        match read_tail(path, TAIL) {
            Ok(lines) => {
                self.lines = lines;
                self.note = "Nothing written yet.".into();
            }
            Err(e) => {
                self.lines.clear();
                self.note = format!("Cannot read it: {e}");
            }
        }
    }

    fn scroll_to(&mut self, lines: usize) {
        let paused = self.scroll > 0;
        self.scroll = lines.min(self.height.saturating_sub(self.page));
        if paused && self.scroll == 0 {
            self.read();
        }
    }

    fn key(&mut self, key: Key) {
        match key {
            Key::Up => self.scroll_to(self.scroll + 1),
            Key::Down => self.scroll_to(self.scroll.saturating_sub(1)),
            Key::PageUp => self.scroll_to(self.scroll + self.page),
            Key::PageDown => self.scroll_to(self.scroll.saturating_sub(self.page)),
            Key::Home => self.scroll_to(usize::MAX),
            Key::End => self.scroll_to(0),
            Key::Tab if self.files.len() > 1 => {
                self.shown = (self.shown + 1) % self.files.len();
                self.scroll = 0;
                self.read();
            }
            _ => {}
        }
    }

    fn frame(&mut self, sample: &Sample, v: &View, cols: usize, rows: usize) -> Vec<String> {
        let scr = &v.screen;
        let home = v.home.as_deref();
        let job = &self.job;
        let ago = |ms: u64| fmt_dur(Duration::from_millis(v.now_ms.saturating_sub(ms)));
        let state = if self.ended {
            format!("ended, peak {}", fmt_size(job.peak))
        } else if let Some(t) = job.started_ms.filter(|_| job.state != State::Waiting) {
            format!(
                "{} {}, using {}, peak {}",
                if job.state == State::Killing {
                    "stopping,"
                } else {
                    "running"
                },
                ago(t),
                fmt_size(self.rss),
                fmt_size(job.peak.max(self.rss))
            )
        } else {
            format!("waiting {}", ago(job.queued_ms))
        };
        let pid = format!("PID {}", job.owner_pid);
        let rest = format!(
            "  {state}  ({} free of {})",
            short_size(sample.available),
            short_size(sample.total)
        );
        let folder = status::place(&ui::one_line(&job.cwd), home);
        let command = ui::one_line(&status::short_command(job, home));
        let mut out = vec![
            scr.paint(ui::BOLD, &pid) + &ui::fit(&rest, cols.saturating_sub(pid.len())),
            scr.paint(ui::CYAN, &ui::fit(&folder, cols)),
            ui::fit(&command, cols),
        ];
        if let Some(path) = self.files.get(self.shown) {
            let of = match self.files.len() {
                1 => String::new(),
                n => format!(" ({} of {n})", self.shown + 1),
            };
            let path = ui::one_line(&path.display().to_string());
            let room = cols.saturating_sub(5 + of.len());
            out.push(scr.paint(ui::DIM, &format!("Log{of}: {}", ui::fit_tail(&path, room))));
        }
        out.push(scr.paint(ui::DIM, &"─".repeat(cols)));

        self.page = rows.saturating_sub(out.len() + 1).max(1);
        let body: Vec<String> = if self.lines.is_empty() {
            wrap(&self.note, cols)
        } else {
            self.lines.iter().flat_map(|l| wrap(l, cols)).collect()
        };
        self.height = body.len();
        self.scroll = self.scroll.min(self.height.saturating_sub(self.page));
        let end = self.height - self.scroll;
        out.extend_from_slice(&body[end.saturating_sub(self.page)..end]);

        let tab = if self.files.len() > 1 {
            "   tab next file"
        } else {
            ""
        };
        let help = if self.scroll > 0 {
            format!(
                "Paused, {} below   G follow again   esc back   q quit",
                self.scroll
            )
        } else {
            format!("↑/↓ scroll{tab}   esc back   q quit")
        };
        finish(out, &scr.paint(ui::DIM, &ui::fit(&help, cols)), rows)
    }
}

/// Exactly `rows` lines, with `footer` as the last.
fn finish(mut lines: Vec<String>, footer: &str, rows: usize) -> Vec<String> {
    lines.resize(rows.saturating_sub(1), String::new());
    lines.push(footer.to_string());
    lines
}

/// Every job in the order it is listed: running, then waiting.
fn listed(l: &Ledger) -> Vec<u64> {
    l.running().iter().chain(&l.queue()).map(|e| e.id).collect()
}

#[derive(Default)]
struct App {
    selected: Option<u64>,
    log: Option<Log>,
}

impl App {
    /// Takes in a new sample. When the selected job is gone, selects the first.
    fn update(&mut self, sample: &Sample) {
        let ids = listed(&sample.ledger);
        if !self.selected.is_some_and(|id| ids.contains(&id)) {
            self.selected = ids.first().copied();
        }
        if let Some(log) = &mut self.log {
            log.refresh(sample);
        }
    }

    /// Acts on a key; false to quit.
    fn key(&mut self, key: Key, sample: &Sample) -> bool {
        if key == Key::Quit {
            return false;
        }
        if let Some(log) = &mut self.log {
            if key == Key::Back {
                self.log = None;
            } else {
                log.key(key);
            }
            return true;
        }
        let ids = listed(&sample.ledger);
        let at = ids.iter().position(|id| Some(*id) == self.selected);
        let to = match key {
            Key::Up => at.map(|i| i.saturating_sub(1)),
            Key::Down => at.map(|i| i + 1),
            Key::Home | Key::PageUp => Some(0),
            Key::End | Key::PageDown => Some(usize::MAX),
            Key::Enter => {
                let job = self.selected.and_then(|id| sample.ledger.get(id));
                self.log = job.map(|job| Log::open(job, sample));
                at
            }
            _ => at,
        };
        self.selected = to
            .and_then(|i| ids.get(i.min(ids.len().saturating_sub(1))))
            .copied();
        true
    }

    fn frame(
        &mut self,
        sample: &Sample,
        s: &Settings,
        v: &View,
        cols: usize,
        rows: usize,
    ) -> Vec<String> {
        if let Some(log) = &mut self.log {
            return log.frame(sample, v, cols, rows);
        }
        let text = status::text(sample, s, v);
        let mut lines: Vec<String> = text.lines().map(String::from).collect();
        let room = rows.saturating_sub(1);
        if lines.len() > room {
            // Keep the selected job on the screen.
            let marker = v.marker();
            let at = lines.iter().position(|l| l.starts_with(&marker));
            lines.drain(..at.map_or(0, |i| (i + 1).saturating_sub(room)));
        }
        let help = if self.selected.is_some() {
            "↑/↓ choose a job   enter show its log   q quit"
        } else {
            "q quit"
        };
        finish(lines, &v.screen.paint(ui::DIM, &ui::fit(help, cols)), rows)
    }
}

pub fn run(store: &Store, settings: &Settings, home: Option<String>, every: Duration) -> i32 {
    signals::install();
    let mut sample = match Sample::take(store) {
        Ok(s) => s,
        Err(e) => {
            note!("memgate: cannot read the ledger: {e}");
            return 1;
        }
    };
    let terminal = match Terminal::enter() {
        Ok(t) => t,
        Err(e) => {
            note!("memgate: cannot set up the terminal: {e}");
            return 1;
        }
    };
    let mut app = App::default();
    app.update(&sample);
    let mut next = Instant::now() + every;
    let code = loop {
        if let Some(sig) = signals::received() {
            break Ok(128 + sig);
        }
        let (cols, rows) = ui::size().unwrap_or((80, 24));
        let view = View {
            screen: Screen {
                width: Some(cols),
                ..Screen::stdout()
            },
            home: home.clone(),
            now_ms: sample.now_ms,
            ramp_ms: settings.ramp.as_millis() as u64,
            selected: app.selected,
        };
        draw(&app.frame(&sample, settings, &view, cols, rows));
        let Some(typed) = terminal.read(next.saturating_duration_since(Instant::now())) else {
            break Ok(0);
        };
        if !keys(&typed).into_iter().all(|k| app.key(k, &sample)) {
            break Ok(0);
        }
        if Instant::now() >= next {
            sample = match Sample::take(store) {
                Ok(s) => s,
                Err(e) => break Err(e),
            };
            app.update(&sample);
            next = Instant::now() + every;
        }
    };
    drop(terminal);
    code.unwrap_or_else(|e| {
        note!("memgate: cannot read the ledger: {e}");
        1
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Machine;
    use crate::units::GIB;

    fn sample(jobs: &[(u64, State)]) -> Sample {
        let entries = jobs
            .iter()
            .map(|&(id, state)| Entry {
                id,
                owner_pid: 100 + id as i32,
                owner_start: 1,
                state,
                exclusive: false,
                command: format!("job {id}"),
                cwd: "/w".into(),
                queued_ms: 1000,
                started_ms: (state != State::Waiting).then_some(id),
                reserve: GIB,
                child_pid: None,
                child_start: None,
                rss: 0,
                peak: 0,
                kill_request: None,
                slots: 2,
                gpu: false,
                class: None,
            })
            .collect();
        Sample {
            ledger: Ledger {
                entries,
                ..Default::default()
            },
            procs: Vec::new(),
            total: 24 * GIB,
            available: 13 * GIB,
            now_ms: 5000,
        }
    }

    fn frame(app: &mut App, sample: &Sample, rows: usize) -> Vec<String> {
        let s = Settings::defaults(Machine {
            total: 24 * GIB,
            cpus: 8,
        });
        let v = View {
            screen: Screen {
                tty: true,
                color: false,
                width: Some(80),
            },
            home: None,
            now_ms: sample.now_ms,
            ramp_ms: 60_000,
            selected: app.selected,
        };
        let lines = app.frame(sample, &s, &v, 80, rows);
        assert_eq!(lines.len(), rows);
        for l in &lines {
            assert!(l.chars().count() <= 80, "{l}");
        }
        lines
    }

    #[test]
    fn typed_keys() {
        assert_eq!(
            keys(b"\x1b[A\x1bOBj\x1b[5~\r\t"),
            [
                Key::Up,
                Key::Down,
                Key::Down,
                Key::PageUp,
                Key::Enter,
                Key::Tab
            ]
        );
        assert_eq!(keys(b"\x1b"), [Key::Back]);
        assert_eq!(keys(b"x\x1b[1;5Cq"), [Key::Quit], "others are ignored");
        assert_eq!(keys(b"\x03"), [Key::Quit]);
        assert_eq!(keys(b"\x1b["), []);
    }

    #[test]
    fn log_lines_are_cleaned() {
        assert_eq!(clean("\x1b[1;32mok\x1b[0m\tdone\r"), "ok    done");
        assert_eq!(clean("10%\r50%\r100%"), "100%");
        assert_eq!(clean("\x1b]0;title\x07a\x1b]8;;u\x1b\\b\x07"), "ab");
        assert_eq!(wrap("abcde", 2), ["ab", "cd", "e"]);
        assert_eq!(wrap("", 2), [""]);
    }

    #[test]
    fn tail_drops_the_partial_first_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log");
        std::fs::write(&path, "first\nsecond\nthird\n").unwrap();
        assert_eq!(read_tail(&path, 100).unwrap(), ["first", "second", "third"]);
        assert_eq!(read_tail(&path, 10).unwrap(), ["third"]);
        assert!(read_tail(&dir.path().join("none"), 10).is_err());
    }

    #[test]
    fn selection_moves_and_survives_changes() {
        let s = sample(&[
            (1, State::Running),
            (2, State::Running),
            (3, State::Waiting),
        ]);
        let mut app = App::default();
        app.update(&s);
        assert_eq!(app.selected, Some(1));
        app.key(Key::Up, &s);
        assert_eq!(app.selected, Some(1));
        app.key(Key::Down, &s);
        app.key(Key::Down, &s);
        app.key(Key::Down, &s);
        assert_eq!(app.selected, Some(3));
        let lines = frame(&mut app, &s, 24);
        assert!(lines.iter().any(|l| l.starts_with("> 1  103")), "{lines:?}");
        assert!(lines[23].contains("enter show its log"));
        // Too small for everything: the selected job is still there.
        let lines = frame(&mut app, &s, 4);
        assert!(lines[2].starts_with("> 1  103"), "{lines:?}");

        let s = sample(&[(1, State::Running), (3, State::Running)]);
        app.update(&s);
        assert_eq!(app.selected, Some(3), "started, still selected");
        let s = sample(&[]);
        app.update(&s);
        assert_eq!(app.selected, None);
        assert!(app.key(Key::Enter, &s) && app.log.is_none());
        assert!(frame(&mut app, &s, 24)[23].starts_with("q quit"));
        assert!(!app.key(Key::Quit, &s));
    }

    #[test]
    fn log_scrolls_pauses_and_outlives_the_job() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log");
        let write = |n: usize| {
            let text: String = (1..=n).map(|i| format!("line {i}\n")).collect();
            std::fs::write(&path, text).unwrap();
        };
        write(50);
        let s = sample(&[(1, State::Running)]);
        let mut app = App::default();
        app.update(&s);
        app.key(Key::Enter, &s);
        app.log.as_mut().unwrap().files = vec![path.clone()];
        let gone = sample(&[]);
        app.update(&gone);
        let lines = frame(&mut app, &gone, 24);
        assert!(lines[0].contains("ended"), "{lines:?}");
        assert_eq!(lines[22], "line 50");

        app.key(Key::Up, &gone);
        write(60);
        app.update(&gone);
        let lines = frame(&mut app, &gone, 24);
        assert_eq!(lines[22], "line 49", "paused");
        assert!(lines[23].starts_with("Paused, 1 below"));
        app.key(Key::Home, &gone);
        assert_eq!(frame(&mut app, &gone, 24)[5], "line 1");
        app.key(Key::End, &gone);
        assert_eq!(frame(&mut app, &gone, 24)[22], "line 60");
        app.key(Key::Back, &gone);
        assert!(app.log.is_none());
    }

    #[test]
    fn a_waiting_job_has_no_log_yet() {
        let s = sample(&[(1, State::Waiting)]);
        let mut app = App::default();
        app.update(&s);
        app.key(Key::Enter, &s);
        let lines = frame(&mut app, &s, 24);
        assert!(lines[0].starts_with("PID 101  waiting 4.0s"), "{lines:?}");
        assert!(lines[4].starts_with("This job is waiting"), "{lines:?}");
    }
}
