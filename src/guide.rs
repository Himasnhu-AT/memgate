//! `memgate guide`: the rules, with this machine's limits, for whoever runs
//! commands through memgate without knowing it: mostly AI agents.

use crate::config::{self, Overrides, Settings};
use crate::ui;
use crate::units::short_size;

pub fn main() -> i32 {
    match config::load(&Overrides::default(), None) {
        Ok(r) => {
            ui::print(&text(&r.settings));
            0
        }
        Err(e) => {
            note!("memgate: {e}");
            note!("memgate: see what is wrong: memgate config check");
            2
        }
    }
}

fn text(s: &Settings) -> String {
    let heavy_slots = s.heavy_slots.max(s.gpu_slots).min(s.slots);
    format!(
        "\
MEMGATE GUIDE (for AI agents, scripts and people)

memgate runs a command when the machine has room for it. All terminals and
agents on this machine share one queue.

WHAT TO RUN THROUGH MEMGATE
  Anything that compiles, bundles, tests or uses a lot of memory:
    memgate -- cargo test --workspace
    memgate -- pnpm build
    memgate -- npm test
    memgate -- make -j4
    memgate -- sh -c 'cd app && go build ./...'   (shell syntax needs sh -c)
  Not: ls, git, grep and other quick commands, or dev servers and watchers.
  They would hold a slot for as long as they run.
  Put memgate in front of the whole command once, not inside its scripts.

LIGHT OR HEAVY (limits of this machine)
  Light, the default: up to {light_max} each, starts when {light_start} is free.
    Builds, tests, linters, bundlers.
  Heavy, with --heavy: up to {heavy_max}, starts when {heavy_start} is free.
    Model training, fat-LTO links, anything that needs over {light_max}.
    memgate run --heavy -- python train.py
    memgate run --max-gb 16 -- python train.py    (own cap; also heavy)
  At most {slots} jobs run at once, {heavy_slots} of them heavy. Light jobs don't wait for
  heavy ones, so don't use --heavy just in case: it makes you wait longer.

WAITING IS NORMAL
  \"memgate: waiting: ...\" means the job is queued and starts by itself.
  - Don't cancel it, start it again, or run the command without memgate.
  - The wait counts toward your own tool's timeout. Run long jobs in the
    background, or with a long timeout.
  - See the queue: memgate status --once     (--json for programs)
  - Don't stop jobs that are not yours.

EXIT CODES
  the command's own   it ran; look at its output
  137                 memgate killed it, and says why on stderr:
      over the cap      run it with --heavy, or with fewer workers:
                        memgate run --jobs 2 --test-threads 2 -- COMMAND
      under the floor   the machine ran low; run it again as it is
      over the time     raise --max-secs
      hang gate         don't run it again unchanged; it can freeze the machine
  127 / 126           command not found / cannot be run
  2                   wrong option or config: memgate run -h / config check
  1                   memgate itself failed
  128+N               stopped by signal N

TIPS
  - Two cargo commands in one target folder block each other while both hold
    a slot. Run them one after another.
  - memgate limits cargo, cmake, go, cargo test, nextest, vitest and
    pytest -n auto to a few processes. Others need their own option, for
    example make -j4, never a bare make -j.
  - Many commands: memgate batch FILE (one per line).
  - Settings and where they come from: memgate config show
",
        light_max = short_size(s.light.max),
        light_start = short_size(s.light.start),
        heavy_max = short_size(s.heavy.max),
        heavy_start = short_size(s.heavy.start.max(s.floor).max(s.heavy.reserve)),
        slots = s.slots,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Machine;
    use crate::units::GIB;

    #[test]
    fn guide_has_this_machines_limits_and_fits() {
        let t = text(&Settings::defaults(Machine {
            total: 24 * GIB,
            cpus: 10,
        }));
        assert!(
            t.contains("up to 4 GB each, starts when 4.4 GB is free"),
            "{t}"
        );
        assert!(t.contains("up to 12 GB, starts when 6 GB is free"), "{t}");
        assert!(
            t.contains("At most 4 jobs run at once, 1 of them heavy"),
            "{t}"
        );
        assert!(t.ends_with("memgate config show\n"));
        for line in t.lines() {
            assert!(line.chars().count() <= 80, "{line}");
        }
    }
}
